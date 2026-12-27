// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::desktop_state::spawn_blocking;
use cua_driver_core::{
    action_record::ActionEffect, action_record::ActionEscalation, action_record::ActionEvidence,
    action_record::ActionExecutionRecord, action_record::ActionTransport,
    action_record::ActualDelivery, action_record::EscalationKind, action_record::EvidenceKind,
    action_record::RequestedDelivery, protocol::ToolResult,
};
use libc;
use serde_json::Value;

use crate::ax::bindings::{copy_bool_attr, copy_string_attr, AXUIElementRef, Ax};
use crate::ax::exact_target::{addressed_or_focused, probe_focused_element_in_window, AxWindowId};
use crate::key_focus_guard::{menu_would_raise, stacked};
use cua_driver_core::pacing::poll_until;

use super::action_common::{input_refusal, run_guarded_with_snapshot, run_input};

const SLOW_PRESS_KEY_LOG_MS: u64 = 1_000;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
struct PressKeyTimings {
    popup_check: u64,
    menu_equiv: u64,
    gate: u64,
    toolkit_detect: u64,
    key_scope_enter: u64,
    cursor_pos: u64,
    watch_snap: u64,
    deliver: u64,
    watch_detect: u64,
    chromium_check: u64,
    key_scope_drop: u64,
    total: u64,
}

fn elapsed_ms(started: std::time::Instant) -> u64 {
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
            cursor_pos_ms = timings.cursor_pos,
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
            cursor_pos_ms = timings.cursor_pos,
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

#[derive(Debug)]
enum PressKeyDeliveryOutcome {
    Confirmed,
    Unverifiable,
    Failed(anyhow::Error),
}

fn map_delivery_outcome(result: anyhow::Result<bool>) -> PressKeyDeliveryOutcome {
    match result {
        Ok(true) => PressKeyDeliveryOutcome::Confirmed,
        Ok(false) => PressKeyDeliveryOutcome::Unverifiable,
        Err(error) => PressKeyDeliveryOutcome::Failed(error),
    }
}

fn validate_post_target(pid: i32) -> anyhow::Result<()> {
    // Both SLEventPostToPid and CGEventPostToPid are void APIs. A successful
    // call proves only that the request was accepted for posting, not that the
    // target consumed it. Reject the one positive pre-post failure oracle macOS
    // exposes: a process that no longer exists.
    crate::apps::process_exists(pid).map_err(|error| {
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
    mut classify_web_area: impl FnMut(&E) -> super::type_text::WebAreaClassification,
    mut read_state: impl FnMut(&E) -> Option<AxKeyState>,
    dispatch: impl FnOnce() -> anyhow::Result<()>,
    poll: impl FnOnce(&mut dyn FnMut() -> bool) -> bool,
) -> anyhow::Result<bool> {
    use super::type_text::{web_readback_is_untrusted, WebAreaClassification};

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
    dispatch_with_ax_oracle_with(
        || match (explicit_element_ptr, cached_focused) {
            (None, Some(element)) => element,
            _ => addressed_or_focused(pid, window_id, explicit_element_ptr),
        },
        |el| super::type_text::classify_target_web_area(pid, Some(**el as usize), window_id),
        |el| read_native_ax_key_state(**el as usize),
        dispatch,
        |check| poll_until(AX_ORACLE_WAIT, AX_ORACLE_POLL, || check().then_some(())).is_some(),
    )
}

/// Longest the oracle waits for the element to publish the key's effect.
const AX_ORACLE_WAIT: std::time::Duration = std::time::Duration::from_millis(60);
/// Interval between the oracle's reads of the element.
const AX_ORACLE_POLL: std::time::Duration = std::time::Duration::from_millis(5);

fn ax_state_changed(before: &AxKeyState, after: &AxKeyState) -> bool {
    matches!((&before.value, &after.value), (Some(before), Some(after)) if before != after)
        || matches!((before.selected, after.selected), (Some(before), Some(after)) if before != after)
}

/// The legacy payload of a delivered key, with the foreground escalation when an
/// unverifiable background key went to a Chromium or Electron app.
fn delivered_structured(confirmed: bool, foreground: bool, chromium_embedder: bool) -> Value {
    let mut structured = serde_json::json!({
        "path": if foreground { "key_events_fg" } else { "key_events" },
        "verified": confirmed,
        "effect": if confirmed { "confirmed" } else { "unverifiable" },
    });
    if !confirmed {
        if let Some(escalation) =
            super::chromium_background_key_escalation(foreground, chromium_embedder)
        {
            structured["escalation"] = escalation;
        }
    }
    structured
}

fn action_record(
    confirmed: bool,
    foreground: bool,
    chromium_embedder: bool,
) -> ActionExecutionRecord {
    let effect = if confirmed {
        ActionEffect::Confirmed
    } else {
        ActionEffect::Unverifiable
    };
    let transport = if foreground {
        ActionTransport::MacosCgEventHid
    } else {
        ActionTransport::MacosCgEventPid
    };
    let requested = if foreground {
        RequestedDelivery::Foreground
    } else {
        RequestedDelivery::Background
    };
    let actual = if foreground {
        ActualDelivery::Foreground
    } else {
        ActualDelivery::Background
    };
    let mut record =
        ActionExecutionRecord::builder(effect, transport, requested).actual_delivery(actual);
    if confirmed {
        record = record.evidence(ActionEvidence {
            kind: EvidenceKind::AccessibilityReadback,
            detail: "the same native AX element changed value or selection after the key post"
                .into(),
        });
    } else {
        record = record.evidence(ActionEvidence {
            kind: EvidenceKind::NativeApiResult,
            detail: if foreground {
                "the key events were constructed and the foreground HID post was attempted".into()
            } else {
                "the key events were constructed and the PID-routed post was attempted".into()
            },
        });
        if super::chromium_background_key_escalation(foreground, chromium_embedder).is_some() {
            record = record.escalation(ActionEscalation {
                kind: EscalationKind::RetryWithForegroundDelivery,
                detail: Some(super::CHROMIUM_BACKGROUND_KEY_NOTE.into()),
            });
        }
    }
    record.build().expect("press_key record is valid")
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
    !foreground && !pixel_form && crate::input::keyboard::opens_popup_menu(key, modifiers)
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
    windows: Option<&mut crate::windows::OnScreenWindows>,
) -> (Option<ToolResult>, Option<FocusedElementProbe>) {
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
            && !super::popup::popup_menu_is_open(element)
            && menu_would_raise(pid, window_id, windows)
            && !super::popup::is_page_drawn_dropdown(pid, window_id, element))
        .then(|| {
            let current = unsafe { copy_string_attr(element, "AXValue") }.unwrap_or_default();
            let label = super::menu_raise::label(element);
            let target = match element_index {
                Some(_) => super::menu_raise::describe(element_index, "AXPopUpButton", &label),
                None => format!("the focused AXPopUpButton \"{label}\""),
            };
            super::menu_raise::refusal(
                pid,
                window_id,
                &target,
                super::menu_raise::Menu::PopupOpen,
                doing,
                Some(&current),
            )
        })
    });
    (refusal, observed)
}

#[cfg(test)]
fn should_clear_after_gate(
    has_snapshot: bool,
    elapsed: std::time::Duration,
    policy: cua_driver_core::background_retry::RetryPolicy,
) -> bool {
    has_snapshot && elapsed >= policy.unproven_pause.min(policy.unresponsive_pause)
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
    let Some(route) =
        crate::windows::PanelRoute::find_with_focused(pid, Some(wid), true, cached_focused)
    else {
        return crate::input::keyboard::press_key_direct(pid, key, modifiers);
    };
    if !crate::input::keyboard::press_key_while(route.recipient, key, modifiers, || {
        route.holds(pid, Some(wid))
    })? {
        anyhow::bail!("the panel closed before the key was sent, so nothing was sent");
    }
    Ok(())
}

fn delivery_failed(error: anyhow::Error) -> ToolResult {
    if let Some(refusal) = input_refusal(&error) {
        return refusal;
    }
    let message = format!(
        "press_key delivery failed: {error}. Read the window with get_window_state before \
         sending the key again"
    );
    ToolResult::error(&message).with_structured(serde_json::json!({
        "code": "delivery_failed",
        "message": message,
    }))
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
) -> Option<ToolResult> {
    if !is_screen_sharing || !has_modifiers || (foreground && window_id.is_some()) {
        return None;
    }
    Some(
        ToolResult::error(
            "Screen Sharing modifier hotkeys require delivery_mode:\"foreground\" and window_id \
             so Cua Driver can deliver physical modifier transitions safely.",
        )
        .with_structured(serde_json::json!({
            "code": "SCREEN_SHARING_REQUIRES_FOREGROUND_HID",
            "effect": "refused",
            "escalation": {
                "recommended": "foreground",
                "reason": "Screen Sharing does not forward modifier state from background \
                           PID-routed base-key events.",
                "requires": ["window_id"]
            }
        })),
    )
}

impl super::backend::Native {
    pub(super) async fn deliver_press_key(
        &self,
        input: cua_driver_core::os_backend::Input<Self, cua_driver_core::os_backend::Key>,
    ) -> ToolResult {
        let call_started = std::time::Instant::now();
        let desktop = input.desktop;
        let pid = input.pid as i32;
        let foreground = input.call.delivery.is_foreground();
        let mut logged_window_id = input.window_id.and_then(|wid| u32::try_from(wid).ok());
        let mut timings = PressKeyTimings::default();
        let mut key_scope: Option<crate::input::skylight::WindowKeyScope> = None;
        let result = self
            .deliver_press_key_inner(input, &mut logged_window_id, &mut key_scope, &mut timings)
            .await;
        if let Some(scope) = key_scope.take() {
            let drop_started = std::time::Instant::now();
            scope.release_async().await;
            timings.key_scope_drop = elapsed_ms(drop_started);
        }
        timings.total = elapsed_ms(call_started);
        log_press_key_timings(
            pid,
            logged_window_id,
            foreground,
            desktop,
            result.is_error != Some(true),
            &timings,
        );
        result
    }

    async fn deliver_press_key_inner(
        &self,
        input: cua_driver_core::os_backend::Input<Self, cua_driver_core::os_backend::Key>,
        logged_window_id: &mut Option<u32>,
        key_scope: &mut Option<crate::input::skylight::WindowKeyScope>,
        timings: &mut PressKeyTimings,
    ) -> ToolResult {
        let cua_driver_core::os_backend::Input {
            call,
            action,
            desktop,
            pid,
            window_id,
            element: resolved,
            point,
        } = input;
        let cua_driver_core::os_backend::Key {
            key,
            modifiers,
            locked: locked_input,
        } = action;
        if desktop {
            let key_for_input = key.clone();
            let cursor_started = std::time::Instant::now();
            super::cursor_tools::position_desktop_keyboard_cursor(&self.state, &call).await;
            timings.cursor_pos = elapsed_ms(cursor_started);
            let prompt = call.prompt;
            let deliver_started = std::time::Instant::now();
            crate::input::skylight::invalidate_primed_key_windows();
            let pressed = run_input("desktop press_key", move || {
                let modifiers: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                crate::input::keyboard::press_key_global(prompt, &key_for_input, &modifiers)
            })
            .await;
            timings.deliver = elapsed_ms(deliver_started);
            crate::input::skylight::invalidate_primed_key_windows();
            crate::apps::invalidate_frontmost_pid_cache();
            return match pressed {
                Ok(()) => cua_driver_core::os_backend::desktop_input_result(
                    format!("Pressed '{key}' on the desktop."),
                    "hid",
                ),
                Err(failure) => failure,
            };
        }
        let pid = pid as i32;
        let delivery_mode = call.delivery;
        let mut modifiers = modifiers;
        let key_raw = key;
        let (element_index, window_id, pre_focus_guard) = resolved.into_parts(window_id);
        let window_id = match super::native_window_id(window_id) {
            Ok(window_id) => window_id,
            Err(error) => return error,
        };
        *logged_window_id = window_id;

        if let Err(error) = validate_post_target(pid) {
            return delivery_failed(error);
        }

        // Remap "+" / "plus" → "=" + Shift (same physical key on US layout).
        let key = if key_raw == "+" || key_raw == "plus" {
            if !modifiers.iter().any(|m| m.eq_ignore_ascii_case("shift")) {
                modifiers.push("shift".to_string());
            }
            "=".to_string()
        } else {
            key_raw.clone()
        };
        let display_key = key_raw.clone();
        // delivery_mode gates the raise: background (default) never fronts the
        // window (auth-envelope post, even with window_id); foreground is the
        // explicit NSMenu-activation rung. Matches click/type_text.

        let fg = delivery_mode.is_foreground();

        // Argument-shape errors are reported before any gating or retained
        // lookups: a malformed call must fail the same way regardless of
        // background-target state.
        if !modifiers.is_empty() && !(fg && window_id.is_some()) {
            if let Some(error) = screen_sharing_modifier_delivery_error(
                crate::input::keyboard::is_screen_sharing_pid(pid),
                true,
                fg,
                window_id,
            ) {
                return error;
            }
        }
        let pre_focus_ptr: Option<usize> = pre_focus_guard.as_ref().map(|g| g.as_ptr());
        let mut action_snapshot = crate::windows::ActionWindowSnapshot::default();
        let mut allow_cached_window = !fg && !locked_input && point.is_none();
        if !fg {
            // The reads below must not see the focus from before a click that
            // was just sent.
            crate::input::order::FAST_CLICK
                .passed(crate::input::order::SETTLE)
                .await;
        }

        // An arrow, Space or Return on a closed popup button opens its menu,
        // and in a window another app covers that raises the window above the
        // user's. Refuse before anything is sent; set_value chooses the item
        // by typing instead.
        if let Some(wid) = window_id {
            let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
            if key_may_open_background_popup(fg, point.is_some(), &key, &modifier_refs) {
                let popup_started = std::time::Instant::now();
                let target = pre_focus_guard.clone();
                let doing = format!("pressing \"{display_key}\"");
                let mut windows = std::mem::take(action_snapshot.on_screen_mut());
                let outcome = spawn_blocking(move || {
                    let snap_before = cua_driver_core::desktop_state::desktop().snapshot();
                    let focus_obs_before = u32::try_from(pid)
                        .ok()
                        .and_then(crate::events::active_focused_element_observer_state);
                    let (refusal, observed) = popup_key_refusal_with_focused(
                        pid,
                        wid,
                        element_index,
                        target.as_ref().map(|guard| guard.as_ptr()),
                        &doing,
                        Some(&mut windows),
                    );
                    let cached = observed.and_then(|(in_window, element_window)| {
                        let pid_u32 = u32::try_from(pid).ok()?;
                        let (observer_generation, focus_epoch) = focus_obs_before?;
                        snap_before.connected.then_some((
                            in_window,
                            element_window,
                            crate::windows::FocusedElementStamp {
                                pid: pid_u32,
                                observer_generation,
                                epoch: snap_before.epoch,
                                focus_epoch,
                            },
                        ))
                    });
                    (refusal, windows, cached)
                })
                .await
                .ok();
                timings.popup_check = elapsed_ms(popup_started);
                if let Some((refusal, windows, cached)) = outcome {
                    if let Some(refusal) = refusal {
                        return refusal;
                    }
                    *action_snapshot.on_screen_mut() = windows;
                    if let Some((in_window, element_window, stamp)) = cached {
                        action_snapshot.seed_focused_element(wid, in_window, element_window, stamp);
                    }
                }
            }
        }

        // ── Menu key equivalents in a background app (#7892) ──
        // Background key events never reach a native app's menu key
        // equivalents (cmd+a Select All in TextEdit). Such a
        // combo runs its menu item through accessibility, or is refused when
        // macOS keeps the item disabled. The route takes its own lease, so it
        // runs before the gate below.
        if should_route_background_menu_equivalent(fg, locked_input, window_id) {
            if let Some(wid) = window_id {
                let menu_started = std::time::Instant::now();
                if super::menu_equivalent::Combo::parse(&modifiers, &key).is_some() {
                    // Menu-equivalent lookup walks AX menus and may acquire a
                    // key scope or run focus_by_pixel; discard any earlier
                    // snapshot before entering it.
                    action_snapshot.invalidate_after_mutation();
                    allow_cached_window = false;
                    crate::windows::invalidate_window_description_cache();
                }
                let chord_display = super::menu_equivalent::format_chord_display(&modifiers, &key);
                let dispatch = super::menu_equivalent::try_run_background_menu_equivalent(
                    super::menu_equivalent::BackgroundMenuTarget {
                        state: &self.state,
                        call: &call,
                        pid,
                        window_id: wid,
                        modifiers: &modifiers,
                        key: &key,
                        key_display: chord_display,
                        point,
                        element_guard: pre_focus_guard.clone(),
                        element_index,
                    },
                    move |ptr| {
                        crate::input::ax_actions::with_confirmed_key_focus(
                            Some(ptr),
                            crate::input::ax_actions::focus_element,
                            |target| {
                                crate::input::ax_actions::element_has_keyboard_focus(pid, target)
                            },
                            || Ok(()),
                        )
                        .map_err(delivery_failed)
                    },
                )
                .await;
                timings.menu_equiv = elapsed_ms(menu_started);
                match dispatch {
                    super::menu_equivalent::BackgroundMenuDispatch::Handled(result) => {
                        crate::apps::invalidate_frontmost_pid_cache();
                        return result;
                    }
                    super::menu_equivalent::BackgroundMenuDispatch::FallThrough(scope) => {
                        if scope.is_some() {
                            action_snapshot.invalidate_after_mutation();
                            allow_cached_window = false;
                            crate::windows::invalidate_window_description_cache();
                            crate::apps::invalidate_frontmost_pid_cache();
                        }
                        *key_scope = scope;
                    }
                }
            }
        }

        // ── Exact-target background gate (macOS background input v1) ──
        // A window-addressed background key is process-scoped transport: it
        // must prove exact delivery to the requested window (fresh AXWindows
        // membership, not minimized/hidden, no competing same-pid keyboard
        // destination, proven element ancestry) BEFORE anything is sent —
        // including the px focus click. delivery_mode:"foreground" stays the
        // caller's explicit last resort and is not gated here.
        if !fg && point.is_none() && element_index.is_none() && is_paste_combo(&modifiers, &key) {
            action_snapshot.on_screen_mut().clear();
            allow_cached_window = false;
            if let Some(wid) = window_id {
                let chrome = spawn_blocking(move || {
                    super::type_text::is_browser_pid(pid)
                        && super::type_text::window_focus_is_browser_chrome_field(pid, wid)
                })
                .await
                .unwrap_or(false);
                if chrome {
                    return ToolResult::error(
                        "press_key: the browser's focused field is its own address/search bar, \
                         not a page field, so the paste was not sent. Focus the page field \
                         first (type_text with x,y, or a snapshot element_token), or use \
                         browser_cdp with Input.insertText for page text.",
                    )
                    .with_structured(serde_json::json!({
                        "code": "paste_target_is_browser_chrome",
                        "delivered": false
                    }));
                }
            }
        }

        let under_lock = match window_id.filter(|_| !fg) {
            Some(wid) => {
                let gate_started = std::time::Instant::now();
                let action = super::window_keyboard_action(
                    cua_driver_core::background_input::BackgroundAction::GenericKey,
                );
                let gate = super::gate_from_snapshot_with_cached_window(
                    &mut action_snapshot,
                    pid,
                    wid,
                    pre_focus_ptr,
                    action,
                    locked_input,
                    allow_cached_window,
                )
                .await;
                timings.gate = elapsed_ms(gate_started);
                match gate {
                    Ok(under_lock) => under_lock,
                    Err(refusal) => return refusal,
                }
            }
            None => false,
        };

        // The addressed window must be the app's confirmed key window before
        // any key (or focus click) goes out; otherwise refuse (window_not_key).
        // Under a lock it cannot be confirmed, and the caller accepted that.
        if key_scope.is_none() {
            let hints = match window_id.filter(|_| !fg && !under_lock) {
                Some(wid) => super::KeyScopeHints {
                    focused_window: action_snapshot.cached_focused_window_with_epoch(),
                    focused_element_window: action_snapshot
                        .cached_focused_element_window_with_stamp(pid, wid),
                    on_screen: action_snapshot
                        .on_screen()
                        .as_deref()
                        .is_some()
                        .then(|| action_snapshot.on_screen().clone()),
                },
                None => super::KeyScopeHints::default(),
            };
            match super::acquire_key_scope_with_hints(pid, window_id, fg || under_lock, hints).await
            {
                Ok((scope, scope_timings)) => {
                    timings.toolkit_detect = scope_timings.toolkit_detect_ms;
                    timings.key_scope_enter = scope_timings.key_scope_enter_ms;
                    *key_scope = scope;
                }
                Err(refusal) => return refusal,
            }
        }
        if key_scope
            .as_ref()
            .is_some_and(|scope| scope.mutated_focus())
        {
            action_snapshot.clear_focus_after_scope_mutation();
        }

        if let (true, Some(wid), Some(_)) = (under_lock, window_id, point) {
            return super::locked_pixel_refusal(pid, wid);
        }

        // px form: pixel-click to focus, then the key goes to the focused element.
        // Reuses click's translation + delivery_mode; after it, deliver via the
        // plain background path (the focus-click already handled fronting if fg).
        let px_focus = point.is_some();
        if let Some(point) = point {
            action_snapshot.invalidate_after_mutation();
            if let Err(e) = super::focus_by_pixel(
                &self.state,
                cua_driver_core::os_backend::FocusClick {
                    pid: pid as u32,
                    window_id: window_id.map(u64::from),
                    point,
                    parent: &call,
                    native: false,
                },
                fg,
                None,
            )
            .await
            {
                return e;
            }
        }

        // Validate window existence and ownership before moving the cursor,
        // snapshotting windows, or entering foreground HID activation so a
        // closed window fails fast instead of waiting on focus settle.
        if fg && !px_focus {
            action_snapshot.on_screen_mut().clear();
            if let Some(wid) = window_id {
                match spawn_blocking(move || {
                    crate::input::skylight::check_window_owner(pid as libc::pid_t, wid)
                })
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => return error.to_tool_result(),
                    Err(error) => {
                        return delivery_failed(anyhow::anyhow!(
                            "window ownership check task failed: {error}"
                        ));
                    }
                }
            }
        }

        // The px form's focus click already moved the cursor. Otherwise place
        // a named session's cursor on the element, or its remembered position,
        // or the window centre, so a keyboard-first session stays visible.
        if !px_focus {
            let cursor_started = std::time::Instant::now();
            let known_bounds = window_id
                .and_then(|wid| action_snapshot.cached_window_description(wid))
                .map(|w| w.bounds.clone());
            super::cursor_tools::position_keyboard_cursor_with_bounds(
                &self.state,
                &call,
                window_id,
                pre_focus_guard.as_ref(),
                known_bounds,
            )
            .await;
            timings.cursor_pos = elapsed_ms(cursor_started);
        }

        // ── Focus-suppression wrap (Swift WindowChangeDetector + FocusGuard) ──
        // Single-key presses can fire autocomplete (Return on a search
        // box opens a results popover) or trigger menu shortcuts that
        // open windows.
        //
        // The AX focus_element() pre-write also runs inside the closure
        // so any reflex activations it triggers are caught by both the
        // wildcard snapshot suppressor and the targeted FocusGuard lease.
        // Run `prior_front()` and `WindowChangeDetector::snapshot_with_windows`
        // off the Tokio async worker because both can issue synchronous
        // WindowServer IPCs.
        let watch_started = std::time::Instant::now();
        let snap_result = spawn_blocking(move || {
            let prior_front = action_snapshot.prior_front();
            let watch_snapshot =
                crate::window_change_detector::WindowChangeDetector::snapshot_with_windows(
                    prior_front,
                    action_snapshot.on_screen_mut(),
                );
            (action_snapshot, prior_front, watch_snapshot)
        })
        .await;
        timings.watch_snap = elapsed_ms(watch_started);
        let (action_snapshot, prior_front, watch_snapshot) = match snap_result {
            Ok(tuple) => tuple,
            Err(error) => {
                return delivery_failed(anyhow::anyhow!(
                    "window-change snapshot task failed: {error}"
                ));
            }
        };
        let stack = action_snapshot.on_screen().as_deref().map(stacked);
        let reuse_cached_focus = !fg && !px_focus && !under_lock && pre_focus_guard.is_none();
        let cached_focused_window = reuse_cached_focus
            .then(|| action_snapshot.cached_focused_window_with_epoch())
            .flatten();
        let cached_focused_element = reuse_cached_focus
            .then(|| {
                window_id.and_then(|wid| {
                    action_snapshot.cached_focused_element_in_window_with_stamp(pid, wid)
                })
            })
            .flatten();
        let prompt = call.prompt;
        let (result, changes, guarded_timings) = run_guarded_with_snapshot(
            (!fg).then_some(pid),
            prior_front,
            "press_key.CGEvent",
            watch_snapshot,
            stack,
            move || {
                let pre_focus_ptr = pre_focus_guard.as_ref().map(|guard| guard.as_ptr());
                let m: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                // Foreground rung: keep the exact target frontmost through a genuine
                // physical HID key down/up pair, then restore. PID-routed events without the
                // authentication envelope reach NSMenu, but Chromium/Electron may
                // silently discard them even while frontmost; the guarded HID route
                // is accepted by both. Skipped when px-focus already handled the
                // target-specific foreground transition.
                if fg && !px_focus {
                    cua_driver_core::desktop_state::desktop().note_activation();
                    let wid = window_id.ok_or_else(|| {
                        anyhow::anyhow!("delivery_mode=foreground requires window_id for press_key")
                    })?;
                    // A sheet the Open and Save Panel Service draws takes its
                    // keys in that process; the HID queue only reaches the
                    // app that owns the frame.
                    if let Some(route) = crate::windows::PanelRoute::find(pid, Some(wid), true) {
                        return dispatch_with_ax_oracle(pid, window_id, pre_focus_ptr, || {
                            if crate::input::keyboard::press_key_while(
                                route.recipient,
                                &key,
                                &m,
                                || route.holds(pid, Some(wid)),
                            )? {
                                Ok(())
                            } else {
                                anyhow::bail!(
                                    "the panel closed before the key was sent, so nothing was sent"
                                )
                            }
                        });
                    }
                    return dispatch_with_ax_oracle(pid, window_id, pre_focus_ptr, || {
                        crate::input::skylight::with_foreground_hid_activation_verified_owner(
                            pid as libc::pid_t,
                            wid,
                            || {
                                // Activation may replace the first responder; confirm inside the HID guard.
                                crate::input::ax_actions::with_confirmed_key_focus(
                                    pre_focus_ptr,
                                    crate::input::ax_actions::focus_element,
                                    |target| {
                                        crate::input::ax_actions::element_has_keyboard_focus(
                                            pid, target,
                                        )
                                    },
                                    || {
                                        crate::input::keyboard::press_key_bare_global(
                                            prompt, pid, &key, &m,
                                        )
                                    },
                                )
                            },
                        )
                    });
                }
                // locked_input under a lock: the key alone, only while the
                // gate still holds, with nothing read back.
                if let Some(wid) = window_id.filter(|_| under_lock) {
                    if !crate::input::keyboard::press_key_while(pid, &key, &m, || {
                        super::locked_keys_may_send(pid, wid)
                    })? {
                        anyhow::bail!("{}", super::LOCKED_KEYS_STOPPED);
                    }
                    return Ok(false);
                }
                // Re-validate cached intra-request AX focus observations after
                // hopping onto the blocking worker thread.
                let desktop_snap = cua_driver_core::desktop_state::desktop().snapshot();
                let focus_obs = u32::try_from(pid)
                    .ok()
                    .and_then(crate::events::active_focused_element_observer_state);
                let valid_focused_element = cached_focused_element.and_then(|(el, stamp)| {
                    stamp
                        .matches(pid, desktop_snap.connected, desktop_snap.epoch, focus_obs)
                        .then_some(el)
                });
                let valid_focused_window = cached_focused_window.and_then(|(win, epoch)| {
                    (desktop_snap.connected && desktop_snap.epoch == epoch).then_some(win)
                });
                // background (default): auth-envelope post, no raise.
                dispatch_with_ax_oracle_cached(
                    pid,
                    window_id,
                    pre_focus_ptr,
                    valid_focused_element,
                    || {
                        crate::input::ax_actions::with_confirmed_key_focus(
                            pre_focus_ptr,
                            crate::input::ax_actions::focus_element,
                            |target| {
                                crate::input::ax_actions::element_has_keyboard_focus(pid, target)
                            },
                            || match window_id {
                                Some(wid) if !fg && !locked_input => {
                                    press_background_key_with_focused(
                                        pid,
                                        wid,
                                        &key,
                                        &m,
                                        valid_focused_window,
                                    )
                                }
                                _ => crate::input::keyboard::press_key(pid, &key, &m),
                            },
                        )
                    },
                )
            },
        )
        .await;
        timings.deliver = guarded_timings.deliver_ms;
        timings.watch_detect = guarded_timings.watch_detect_ms;

        match map_delivery_outcome(result) {
            outcome @ (PressKeyDeliveryOutcome::Confirmed
            | PressKeyDeliveryOutcome::Unverifiable) => {
                let confirmed = matches!(outcome, PressKeyDeliveryOutcome::Confirmed);
                let label = if fg {
                    " (delivery_mode:foreground)"
                } else {
                    ""
                };
                let chromium_embedder = if !fg && !confirmed && !under_lock {
                    let chromium_started = std::time::Instant::now();
                    let is_chromium =
                        spawn_blocking(move || super::type_text::is_chromium_embedder(pid))
                            .await
                            .unwrap_or(false);
                    timings.chromium_check = elapsed_ms(chromium_started);
                    is_chromium
                } else {
                    false
                };
                let mut structured = delivered_structured(confirmed, fg, chromium_embedder);
                let note = if under_lock {
                    structured["locked_input"] = true.into();
                    super::UNDER_LOCK_NOTE.to_owned()
                } else if structured.get("escalation").is_some() {
                    format!(" {}", super::CHROMIUM_BACKGROUND_KEY_NOTE)
                } else {
                    String::new()
                };
                changes
                    .result(
                        format!("✅ Pressed {display_key} on pid {pid}{label}.{note}"),
                        structured,
                    )
                    .with_action_record(action_record(confirmed, fg, chromium_embedder))
            }
            PressKeyDeliveryOutcome::Failed(error) => delivery_failed(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            assert_eq!(result.is_error, Some(true));
            let structured = result.structured_content.unwrap();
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
        assert_eq!(
            failure.structured_content.as_ref().unwrap()["code"],
            "target_focus_unconfirmed"
        );
        assert_eq!(
            failure.structured_content.as_ref().unwrap()["effect"],
            "refused"
        );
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
            Some(42),
            |_| anyhow::bail!("focus unavailable"),
            |_| panic!("must not confirm failed focus"),
            || -> anyhow::Result<()> { panic!("must not dispatch") },
        );
        assert_eq!(failed.unwrap_err().to_string(), "focus unavailable");
        crate::input::ax_actions::with_confirmed_key_focus(
            None,
            |_| panic!("window key has no element"),
            |_| panic!("window key has no element"),
            || Ok(()),
        )
        .unwrap();
    }

    #[test]
    fn delivery_outcome_mapper_distinguishes_confirmed_unverifiable_and_failed() {
        assert!(matches!(
            map_delivery_outcome(Ok(true)),
            PressKeyDeliveryOutcome::Confirmed
        ));
        assert!(matches!(
            map_delivery_outcome(Ok(false)),
            PressKeyDeliveryOutcome::Unverifiable
        ));
        let failed = map_delivery_outcome(Err(anyhow::anyhow!("post rejected")));
        assert!(matches!(failed, PressKeyDeliveryOutcome::Failed(_)));
    }

    #[test]
    fn accepted_without_oracle_has_no_escalation_but_ax_change_confirms() {
        let unverifiable = action_record(false, false, false).public_result().unwrap();
        assert_eq!(
            unverifiable.effect,
            cua_driver_contract::ActionEffect::Unverifiable
        );
        assert_eq!(
            unverifiable.delivery.unwrap().mode,
            cua_driver_contract::ActionDeliveryMode::Background
        );
        assert!(unverifiable.escalation.is_none());

        let confirmed = action_record(true, false, false).public_result().unwrap();
        assert_eq!(
            confirmed.effect,
            cua_driver_contract::ActionEffect::Confirmed
        );
        assert_eq!(confirmed.evidence.unwrap().len(), 1);
        assert!(confirmed.escalation.is_none());
    }

    #[test]
    fn a_background_key_to_a_chromium_app_recommends_foreground() {
        assert_eq!(
            delivered_structured(false, false, true),
            serde_json::json!({
                "path": "key_events",
                "verified": false,
                "effect": "unverifiable",
                "escalation": {
                    "recommended": "foreground",
                    "reason": super::super::CHROMIUM_BACKGROUND_KEY_NOTE,
                    "requires": ["window_id"]
                }
            })
        );
        let public = action_record(false, false, true).public_result().unwrap();
        assert_eq!(
            public.effect,
            cua_driver_contract::ActionEffect::Unverifiable
        );
        assert_eq!(
            public.escalation.unwrap().target,
            cua_driver_contract::ActionEscalationTarget::Foreground
        );
    }

    #[test]
    fn other_key_results_carry_no_escalation() {
        for (confirmed, foreground, chromium_embedder, expected) in [
            (
                false,
                false,
                false,
                serde_json::json!({"path": "key_events", "verified": false, "effect": "unverifiable"}),
            ),
            (
                false,
                true,
                true,
                serde_json::json!({"path": "key_events_fg", "verified": false, "effect": "unverifiable"}),
            ),
            (
                true,
                false,
                true,
                serde_json::json!({"path": "key_events", "verified": true, "effect": "confirmed"}),
            ),
        ] {
            assert_eq!(
                delivered_structured(confirmed, foreground, chromium_embedder),
                expected
            );
            let public = action_record(confirmed, foreground, chromium_embedder)
                .public_result()
                .unwrap();
            assert!(public.escalation.is_none());
        }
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
        assert_eq!(failure.is_error, Some(true));
        assert_eq!(
            failure.structured_content.unwrap()["code"],
            "delivery_failed"
        );
    }

    #[test]
    fn keys_that_open_a_popup_menu_are_checked_only_in_the_background() {
        for key in ["down", "up", "space", " ", "return", "enter", "ArrowDown"] {
            assert!(
                super::key_may_open_background_popup(false, false, key, &[]),
                "{key}"
            );
            // Foreground stays the caller's explicit choice.
            assert!(
                !super::key_may_open_background_popup(true, false, key, &[]),
                "{key}"
            );
            // The pixel form's focus click is gated on its own.
            assert!(
                !super::key_may_open_background_popup(false, true, key, &[]),
                "{key}"
            );
        }
        // Letters type-select an item without opening the menu.
        for key in ["o", "f", "1", "tab", "escape", "left"] {
            assert!(
                !super::key_may_open_background_popup(false, false, key, &[]),
                "{key}"
            );
        }
        assert!(!super::key_may_open_background_popup(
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
        let err = crate::input::skylight::with_foreground_hid_activation(
            std::process::id() as libc::pid_t,
            0,
            || panic!("must not dispatch a key to a closed window"),
        )
        .unwrap_err();
        assert!(
            start.elapsed() < std::time::Duration::from_millis(200),
            "dead window must fail fast without waiting for focus settle"
        );
        let failure = delivery_failed(err);
        assert_eq!(failure.is_error, Some(true));
        let structured = failure.structured_content.unwrap();
        assert_eq!(structured["code"], "window_not_found");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
        assert_eq!(structured["window_id"], 0);
        assert_eq!(
            structured["message"],
            "window_id 0 is closed, stale, or unknown"
        );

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
        let mismatch_structured = mismatch.structured_content.unwrap();
        assert_eq!(mismatch_structured["code"], "window_pid_mismatch");
        assert_eq!(mismatch_structured["owner_pid"], 99);
        assert_eq!(mismatch_structured["window_id"], 122);
    }

    #[test]
    fn pre_key_snapshot_gate_clear_and_popup_reuse() {
        use cua_driver_core::background_retry::RetryPolicy;
        use std::time::Duration;

        let policy = RetryPolicy {
            unproven_regathers: 3,
            unproven_pause: Duration::from_millis(100),
            unproven_budget: Duration::from_millis(5_000),
            unresponsive_budget: Duration::from_millis(5_000),
            unresponsive_pause: Duration::from_millis(250),
        };
        assert!(!should_clear_after_gate(
            false,
            Duration::from_millis(500),
            policy
        ));
        assert!(!should_clear_after_gate(
            true,
            Duration::from_millis(99),
            policy
        ));
        assert!(should_clear_after_gate(
            true,
            Duration::from_millis(100),
            policy
        ));
        assert!(should_clear_after_gate(
            true,
            Duration::from_millis(250),
            policy
        ));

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
        use super::super::type_text::WebAreaClassification;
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
            cursor_pos: 6,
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
        assert_eq!(rendered["cursor_pos"], 6);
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

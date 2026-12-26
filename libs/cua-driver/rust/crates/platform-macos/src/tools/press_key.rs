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

use crate::ax::bindings::{copy_bool_attr, copy_string_attr, AXUIElementRef};
use crate::ax::exact_target::addressed_or_focused;
use crate::key_focus_guard::{menu_would_raise, stacked, KEY_FOCUS};
use crate::window_change_detector::WindowChangeDetector;
use cua_driver_core::pacing::poll_until;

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

fn read_ax_key_state(pid: i32, window_id: Option<u32>, element_ptr: usize) -> Option<AxKeyState> {
    if super::type_text::target_in_web_area(pid, Some((element_ptr, None)), window_id) {
        return None;
    }
    let element = element_ptr as AXUIElementRef;
    let state = AxKeyState {
        value: unsafe { copy_string_attr(element, "AXValue") },
        selected: unsafe { copy_bool_attr(element, "AXSelected") },
    };
    (state.value.is_some() || state.selected.is_some()).then_some(state)
}

fn dispatch_with_ax_oracle(
    pid: i32,
    window_id: Option<u32>,
    explicit_element_ptr: Option<usize>,
    dispatch: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<bool> {
    let element = addressed_or_focused(pid, window_id, explicit_element_ptr);
    let element_ptr = element.as_ref().map(|element| **element as usize);
    let before = element_ptr.and_then(|ptr| read_ax_key_state(pid, window_id, ptr));
    let result = dispatch();
    // Native controls normally publish their new value/selection on the next
    // run-loop turn. Read the exact retained element until it changes, so a
    // focus move cannot become false confirmation from a different control,
    // and give up after the bound.
    let changed = match (&before, element_ptr) {
        (Some(before), Some(ptr)) => poll_until(AX_ORACLE_WAIT, AX_ORACLE_POLL, || {
            read_ax_key_state(pid, window_id, ptr).filter(|after| ax_state_changed(before, after))
        })
        .is_some(),
        _ => false,
    };
    result?;
    Ok(changed)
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
fn popup_key_refusal(
    pid: i32,
    window_id: u32,
    element_index: Option<usize>,
    element_ptr: Option<usize>,
    doing: &str,
    windows: Option<&mut crate::windows::OnScreenWindows>,
) -> Option<ToolResult> {
    let owned = addressed_or_focused(pid, Some(window_id), element_ptr)?;
    let element = *owned;
    (unsafe { copy_string_attr(element, "AXRole") }.as_deref() == Some("AXPopUpButton")
        && !super::set_value::popup_menu_is_open(element)
        && menu_would_raise(pid, window_id, windows)
        && !super::set_value::is_page_drawn_dropdown(pid, window_id, element))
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
pub(super) fn press_background_key(
    pid: i32,
    wid: u32,
    key: &str,
    modifiers: &[&str],
) -> anyhow::Result<()> {
    let Some(route) = crate::windows::PanelRoute::find(pid, Some(wid), true) else {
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
    if let Some(refusal) = crate::security_prompt::tool_result(&error) {
        return refusal;
    }
    if let Some(refusal) = crate::input::skylight::foreground_target_tool_result(&error) {
        return refusal;
    }
    if let Some(refusal) = super::key_focus_unconfirmed_error(&error) {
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
            super::cursor_tools::position_desktop_keyboard_cursor(&self.state, &call).await;
            let prompt = call.prompt;
            let result = spawn_blocking(move || {
                let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                crate::input::keyboard::press_key_global(prompt, &key_for_input, &modifier_refs)
            })
            .await;
            crate::apps::invalidate_frontmost_pid_cache();
            return match result {
                Ok(Ok(())) => cua_driver_core::os_backend::desktop_input_result(
                    format!("Pressed '{key}' on the desktop."),
                    "hid",
                ),
                Ok(Err(error)) => {
                    crate::security_prompt::tool_result(&error).unwrap_or_else(|| {
                        ToolResult::error(format!("desktop press_key failed: {error}"))
                    })
                }
                Err(error) => ToolResult::error(format!("desktop press_key task failed: {error}")),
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

        // An arrow, Space or Return on a closed popup button opens its menu,
        // and in a window another app covers that raises the window above the
        // user's. Refuse before anything is sent; set_value chooses the item
        // by typing instead.
        if let Some(wid) = window_id {
            let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
            if key_may_open_background_popup(fg, point.is_some(), &key, &modifier_refs) {
                let target = pre_focus_guard.clone();
                let doing = format!("pressing \"{display_key}\"");
                let mut windows = std::mem::take(action_snapshot.on_screen_mut());
                let outcome = spawn_blocking(move || {
                    let refusal = popup_key_refusal(
                        pid,
                        wid,
                        element_index,
                        target.as_ref().map(|guard| guard.as_ptr()),
                        &doing,
                        Some(&mut windows),
                    );
                    (refusal, windows)
                })
                .await
                .ok();
                if let Some((refusal, windows)) = outcome {
                    if let Some(refusal) = refusal {
                        return refusal;
                    }
                    *action_snapshot.on_screen_mut() = windows;
                }
            }
        }

        // ── Menu key equivalents in a background app (#7892) ──
        // Background key events never reach a native app's menu key
        // equivalents (cmd+a Select All in TextEdit). Such a
        // combo runs its menu item through accessibility, or is refused when
        // macOS keeps the item disabled. The route takes its own lease, so it
        // runs before the gate below.
        let mut key_scope: Option<crate::input::skylight::WindowKeyScope> = None;
        if should_route_background_menu_equivalent(fg, locked_input, window_id) {
            if let Some(wid) = window_id {
                if super::menu_equivalent::Combo::parse(&modifiers, &key).is_some() {
                    // Menu-equivalent lookup walks AX menus and may acquire a
                    // key scope or run focus_by_pixel; discard any earlier
                    // snapshot before entering it.
                    action_snapshot.invalidate_after_mutation();
                }
                let chord_display = super::menu_equivalent::format_chord_display(&modifiers, &key);
                match super::menu_equivalent::try_run_background_menu_equivalent(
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
                .await
                {
                    super::menu_equivalent::BackgroundMenuDispatch::Handled(result) => {
                        crate::apps::invalidate_frontmost_pid_cache();
                        return result;
                    }
                    super::menu_equivalent::BackgroundMenuDispatch::FallThrough(scope) => {
                        if scope.is_some() {
                            action_snapshot.invalidate_after_mutation();
                            crate::apps::invalidate_frontmost_pid_cache();
                        }
                        key_scope = scope;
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
                let action = super::window_keyboard_action(
                    cua_driver_core::background_input::BackgroundAction::GenericKey,
                );
                let initial_window = action_snapshot.cached_window_description(wid).cloned();
                let outcome = match super::gate_background_keys_with_window(
                    pid,
                    wid,
                    pre_focus_ptr,
                    action,
                    locked_input,
                    initial_window,
                )
                .await
                {
                    Ok(outcome) => outcome,
                    Err(refusal) => return refusal,
                };
                if outcome.retried {
                    action_snapshot.invalidate_after_mutation();
                }
                if let Some(window) = outcome.window {
                    action_snapshot.seed_window_description(window);
                }
                action_snapshot.seed_focused_window(outcome.focused_window, outcome.gate_epoch);
                outcome.under_lock
            }
            None => false,
        };

        // The addressed window must be the app's confirmed key window before
        // any key (or focus click) goes out; otherwise refuse (window_not_key).
        // Under a lock it cannot be confirmed, and the caller accepted that.
        let _key_scope = match key_scope {
            Some(scope) => Some(scope),
            None => {
                let known_focused = action_snapshot.cached_focused_window();
                match super::acquire_key_scope_with_focused(
                    pid,
                    window_id,
                    fg || under_lock,
                    known_focused,
                )
                .await
                {
                    Ok(scope) => scope,
                    Err(refusal) => return refusal,
                }
            }
        };
        if action_snapshot.on_screen().as_deref().is_some()
            && _key_scope.as_ref().is_some_and(|scope| {
                scope.posted_records()
                    || crate::input::pointer_toolkit::detect(pid)
                        == Some(crate::input::pointer_toolkit::PointerReadingToolkit::GdkQuartz)
            })
        {
            action_snapshot.on_screen_mut().clear();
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
        }

        // ── Focus-suppression wrap (Swift WindowChangeDetector + FocusGuard) ──
        // Single-key presses can fire autocomplete (Return on a search
        // box opens a results popover) or trigger menu shortcuts that
        // open windows.
        //
        // The AX focus_element() pre-write also runs inside the closure
        // so any reflex activations it triggers are caught by both the
        // wildcard snapshot suppressor and the targeted FocusGuard lease.
        let prior_front = action_snapshot.prior_front();
        let snapshot = WindowChangeDetector::snapshot_with_windows(
            prior_front,
            action_snapshot.on_screen_mut(),
        );
        let prompt = call.prompt;

        let result = KEY_FOCUS.suppressed(
            (!fg).then_some(pid),
            prior_front,
            "press_key.CGEvent",
            action_snapshot.on_screen().as_deref().map(stacked),
            || async move {
                spawn_blocking(move || {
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
                            anyhow::anyhow!(
                                "delivery_mode=foreground requires window_id for press_key"
                            )
                        })?;
                        // A sheet the Open and Save Panel Service draws takes its
                        // keys in that process; the HID queue only reaches the
                        // app that owns the frame.
                        if let Some(route) =
                            crate::windows::PanelRoute::find(pid, Some(wid), true)
                        {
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
                    // background (default): auth-envelope post, no raise.
                    dispatch_with_ax_oracle(pid, window_id, pre_focus_ptr, || {
                        crate::input::ax_actions::with_confirmed_key_focus(
                            pre_focus_ptr,
                            crate::input::ax_actions::focus_element,
                            |target| {
                                crate::input::ax_actions::element_has_keyboard_focus(pid, target)
                            },
                            || match window_id {
                                Some(wid) if !fg && !locked_input => {
                                    press_background_key(pid, wid, &key, &m)
                                }
                                _ => crate::input::keyboard::press_key(pid, &key, &m),
                            },
                        )
                    })
                })
                .await
            },
        )
        .await;

        crate::apps::invalidate_frontmost_pid_cache();
        let changes = snapshot.detect_async().await;
        crate::apps::invalidate_frontmost_pid_cache();

        let delivery_outcome = match result {
            Ok(result) => map_delivery_outcome(result),
            Err(error) => {
                PressKeyDeliveryOutcome::Failed(anyhow::anyhow!("posting task failed: {error}"))
            }
        };

        match delivery_outcome {
            outcome @ (PressKeyDeliveryOutcome::Confirmed
            | PressKeyDeliveryOutcome::Unverifiable) => {
                let confirmed = matches!(outcome, PressKeyDeliveryOutcome::Confirmed);
                let label = if fg {
                    " (delivery_mode:foreground)"
                } else {
                    ""
                };
                let chromium_embedder = !fg
                    && !confirmed
                    && !under_lock
                    && spawn_blocking(move || super::type_text::is_chromium_embedder(pid))
                        .await
                        .unwrap_or(false);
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
}

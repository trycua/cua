// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use core_foundation::base::CFRelease;
use cua_driver_contract::PressKeyInput;
use cua_driver_core::desktop_state::spawn_blocking;
use cua_driver_core::{
    action_record::{
        ActionEffect, ActionEscalation, ActionEvidence, ActionExecutionRecord, ActionTransport,
        ActualDelivery, EscalationKind, EvidenceKind, RequestedDelivery,
    },
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_typed_projection,
};
use libc;
use serde_json::Value;
use std::sync::Arc;

use crate::apps;
use crate::ax::bindings::{
    copy_bool_attr, copy_string_attr, focused_element_of_pid, AXUIElementRef,
};
use crate::focus_guard;
use crate::window_change_detector::WindowChangeDetector;
use cua_driver_core::security_prompt::PromptInput;

use super::ToolState;

pub struct PressKeyTool {
    state: Arc<ToolState>,
}

impl PressKeyTool {
    pub fn new(state: Arc<ToolState>) -> Self {
        Self { state }
    }
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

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
    if pid <= 0 {
        anyhow::bail!("target pid {pid} is invalid");
    }
    // Both SLEventPostToPid and CGEventPostToPid are void APIs. A successful
    // call proves only that the request was accepted for posting, not that the
    // target consumed it. Reject the one positive pre-post failure oracle macOS
    // exposes: a process that no longer exists. EPERM still proves liveness.
    let status = unsafe { libc::kill(pid, 0) };
    if status == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EPERM) {
        Ok(())
    } else {
        anyhow::bail!("target pid {pid} is not available for event posting: {error}")
    }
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
    let (element_ptr, owns_element) = match explicit_element_ptr {
        Some(ptr) => (Some(ptr), false),
        None => unsafe {
            match window_id {
                Some(wid) => crate::ax::exact_target::focused_element_in_window(pid, wid),
                None => focused_element_of_pid(pid),
            }
        }
        .map(|element| (Some(element as usize), true))
        .unwrap_or((None, false)),
    };
    let before = element_ptr.and_then(|ptr| read_ax_key_state(pid, window_id, ptr));
    let result = dispatch();
    // Native controls normally publish their new value/selection on the next
    // run-loop turn. Read the exact retained element until it changes, so a
    // focus move cannot become false confirmation from a different control,
    // and give up after the bound.
    let changed = match (&before, element_ptr) {
        (Some(before), Some(ptr)) => poll_until(AX_ORACLE_WAIT, AX_ORACLE_POLL, || {
            read_ax_key_state(pid, window_id, ptr)
                .is_some_and(|after| ax_state_changed(before, &after))
        }),
        _ => false,
    };
    if owns_element {
        if let Some(ptr) = element_ptr {
            unsafe { CFRelease(ptr as _) };
        }
    }
    result?;
    Ok(changed)
}

/// Longest the oracle waits for the element to publish the key's effect.
const AX_ORACLE_WAIT: std::time::Duration = std::time::Duration::from_millis(60);
/// Interval between the oracle's reads of the element.
const AX_ORACLE_POLL: std::time::Duration = std::time::Duration::from_millis(5);

/// Read `done` every `poll` until it holds or `wait` passes; whether it held.
fn poll_until(
    wait: std::time::Duration,
    poll: std::time::Duration,
    mut done: impl FnMut() -> bool,
) -> bool {
    let deadline = std::time::Instant::now() + wait;
    loop {
        std::thread::sleep(poll.min(deadline.saturating_duration_since(std::time::Instant::now())));
        if done() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
    }
}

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
/// an `element_token` the window's focused element.
fn popup_key_refusal(
    pid: i32,
    window_id: u32,
    element_index: Option<usize>,
    element_ptr: Option<usize>,
    doing: &str,
) -> Option<ToolResult> {
    let (element, owned) = match element_ptr {
        Some(ptr) => (ptr as AXUIElementRef, false),
        None => (
            unsafe { crate::ax::exact_target::focused_element_in_window(pid, window_id) }?,
            true,
        ),
    };
    let refusal = (unsafe { copy_string_attr(element, "AXRole") }.as_deref()
        == Some("AXPopUpButton")
        && !super::set_value::popup_menu_is_open(element)
        && crate::key_focus_guard::menu_open_would_raise(pid, window_id))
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
    });
    if owned {
        unsafe { CFRelease(element as _) };
    }
    refusal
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
        return crate::input::keyboard::press_key(pid, key, modifiers);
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
    if let Some(refusal) = super::key_focus_unconfirmed_error(&error) {
        return refusal;
    }
    let message = format!("press_key delivery failed: {error}");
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

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "press_key".into(),
        description: "Press and release one key (return, tab, escape, arrows, space, delete, home, end, pageup, \
            pagedown, f1–f12, letter or digit). Background posts to the pid or uses menu shortcut \
            handling. Foreground requires window_id and sends HID events.\n\
            \n\
            An element_token focuses that element first. target_focus_unconfirmed means no key was \
            sent. On covered popup buttons, background up, down, space or return can fail with \
            background_unavailable (popup_menu_would_raise_window). Use set_value for the option. A \
            native AX value or selection change confirms the key. Otherwise the effect is \
            unverifiable.".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "required": ["key"],
            "properties": {
                "session": cua_driver_core::tool_schema::session_schema(),
                "pid": { "type": "integer", "description": "Target process ID." },
                "key": { "type": "string", "description": "Key name." },
                "modifiers": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "cmd, shift, option/alt, ctrl, fn."
                },
                "window_id": { "type": "integer", "description": "Target window; required for foreground. Does not raise by itself." },
                "element_token": cua_driver_core::tool_schema::element_token_schema(),
                "x": { "type": "number", "description": "Screenshot-pixel X: pixel-click to focus, then send the key. With y, no element_token." },
                "y": { "type": "number", "description": "Screenshot-pixel Y (see x)." },
                "scope": { "type": "string", "enum": ["window", "desktop"], "default": "window", "description": "\"desktop\" with no pid/window_id sends to the frontmost app." },
                "delivery_mode": cua_driver_core::tool_schema::delivery_mode_schema_with("Default \"background\": no fronting or focus steal. \"foreground\": briefly front the window, act, restore the prior app; last resort when background did not land."),
                "locked_input": super::locked_input_schema()
            },
            "additionalProperties": false
        }),
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: true,
    })
}

#[async_trait]
impl Tool for PressKeyTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        if args.opt_str("scope").as_deref() == Some("desktop")
            && args.get("pid").is_none()
            && args.get("window_id").is_none()
        {
            let input = match parse_typed_projection::<PressKeyInput>("press_key", &args) {
                Ok(input) => input,
                Err(result) => return result,
            };
            let key = input.key;
            let modifiers = input.modifiers.unwrap_or_default();
            let key_for_input = key.clone();
            super::cursor_tools::position_desktop_keyboard_cursor(&self.state, &args).await;
            let prompt = PromptInput::from_args(&args);
            let result = spawn_blocking(move || {
                let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                crate::input::keyboard::press_key_global(prompt, &key_for_input, &modifier_refs)
            })
            .await;
            return match result {
                Ok(Ok(())) => ToolResult::text(format!("Pressed '{key}' on the desktop."))
                    .with_structured(serde_json::json!({
                        "scope": "desktop",
                        "path": "hid",
                        "effect": "unverifiable"
                    })),
                Ok(Err(error)) => {
                    crate::security_prompt::tool_result(&error).unwrap_or_else(|| {
                        ToolResult::error(format!("desktop press_key failed: {error}"))
                    })
                }
                Err(error) => ToolResult::error(format!("desktop press_key task failed: {error}")),
            };
        }
        let pid = match super::target_pid(&self.state, &args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let key_raw = match args.require_str("key") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let mut modifiers: Vec<String> = args.str_array("modifiers");
        let window_id_arg = args.opt_u64("window_id");
        let resolved = match self.state.snapshots.resolve(pid, &args) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let (element_index, window_id, pre_focus_guard) = resolved.into_parts(window_id_arg);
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
        let delivery_mode = super::DeliveryMode::parse(args.opt_str("delivery_mode").as_deref());
        let fg = delivery_mode.is_foreground();

        // Argument-shape errors are reported before any gating or retained
        // lookups: a malformed call must fail the same way regardless of
        // background-target state.
        let px = args.get("x").and_then(|v| v.as_f64());
        let py = args.get("y").and_then(|v| v.as_f64());
        if px.is_some() && py.is_some() && element_index.is_some() {
            return ToolResult::error(
                "Pass either element_token (ax) or x,y (px) to press_key, not both.",
            );
        }

        if !modifiers.is_empty() {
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

        // An arrow, Space or Return on a closed popup button opens its menu,
        // and in a window another app covers that raises the window above the
        // user's. Refuse before anything is sent; set_value chooses the item
        // by typing instead.
        if let Some(wid) = window_id {
            let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
            if key_may_open_background_popup(fg, px.is_some(), &key, &modifier_refs) {
                let target = pre_focus_guard.clone();
                let doing = format!("pressing \"{display_key}\"");
                let refusal = spawn_blocking(move || {
                    popup_key_refusal(
                        pid,
                        wid,
                        element_index,
                        target.as_ref().map(|guard| guard.as_ptr()),
                        &doing,
                    )
                })
                .await
                .ok()
                .flatten();
                if let Some(refusal) = refusal {
                    return refusal;
                }
            }
        }

        let locked_input = args.get("locked_input").and_then(Value::as_bool) == Some(true);

        // ── Menu key equivalents in a background app (#7892) ──
        // Background key events never reach a native app's menu key
        // equivalents (cmd+a Select All in TextEdit). Such a
        // combo runs its menu item through accessibility, or is refused when
        // macOS keeps the item disabled. The route takes its own lease, so it
        // runs before the gate below.
        let mut key_scope: Option<crate::input::skylight::WindowKeyScope> = None;
        if should_route_background_menu_equivalent(fg, locked_input, window_id) {
            if let Some(wid) = window_id {
                let chord_display = super::menu_equivalent::format_chord_display(&modifiers, &key);
                match super::menu_equivalent::try_run_background_menu_equivalent(
                    super::menu_equivalent::BackgroundMenuTarget {
                        state: &self.state,
                        args: &args,
                        pid,
                        window_id: wid,
                        modifiers: &modifiers,
                        key: &key,
                        key_display: chord_display,
                        px,
                        py,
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
                        return result;
                    }
                    super::menu_equivalent::BackgroundMenuDispatch::FallThrough(scope) => {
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
        if !fg && px.is_none() && element_index.is_none() && is_paste_combo(&modifiers, &key) {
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

        let (_mutation_lease, under_lock) = if !fg {
            if let Some(wid) = window_id {
                match super::gate_background_keys(
                    pid,
                    wid,
                    pre_focus_ptr,
                    super::window_keyboard_action(
                        cua_driver_core::background_input::BackgroundAction::GenericKey,
                    ),
                    locked_input,
                )
                .await
                {
                    Ok((lease, under_lock)) => (Some(lease), under_lock),
                    Err(refusal_result) => return refusal_result,
                }
            } else {
                (None, false)
            }
        } else {
            (None, false)
        };

        // The addressed window must be the app's confirmed key window before
        // any key (or focus click) goes out; otherwise refuse (window_not_key).
        // Under a lock it cannot be confirmed, and the caller accepted that.
        let _key_scope = match key_scope {
            Some(scope) => Some(scope),
            None => match super::acquire_key_scope(pid, window_id, fg || under_lock).await {
                Ok(scope) => scope,
                Err(refusal) => return refusal,
            },
        };

        if let (true, Some(wid), Some(_), Some(_)) = (under_lock, window_id, px, py) {
            return super::locked_pixel_refusal(pid, wid);
        }

        // px form: pixel-click to focus, then the key goes to the focused element.
        // Reuses click's translation + delivery_mode; after it, deliver via the
        // plain background path (the focus-click already handled fronting if fg).
        let px_focus = {
            if let (Some(cx), Some(cy)) = (px, py) {
                if let Err(e) = super::focus_by_pixel(
                    &self.state,
                    pid,
                    window_id,
                    cx,
                    cy,
                    fg,
                    args.opt_str("session"),
                    args.opt_str("_session_id"),
                    false,
                    _mutation_lease.as_ref(),
                )
                .await
                {
                    return e;
                }
                true
            } else {
                false
            }
        };

        // The px form's focus click already moved the cursor. Otherwise place
        // a named session's cursor on the element, or its remembered position,
        // or the window centre, so a keyboard-first session stays visible.
        if !px_focus {
            let element_center = match pre_focus_guard.clone() {
                Some(guard) => spawn_blocking(move || unsafe {
                    crate::ax::bindings::element_screen_center(
                        guard.as_ptr() as crate::ax::bindings::AXUIElementRef
                    )
                })
                .await
                .ok()
                .flatten(),
                None => None,
            };
            super::cursor_tools::position_keyboard_cursor(
                &self.state,
                &args,
                window_id,
                element_center,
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
        let prior_front = apps::frontmost_pid();
        let snapshot = WindowChangeDetector::snapshot(prior_front);
        let prompt = PromptInput::from_args(&args);

        let result = focus_guard::with_focus_suppressed(
            (!fg).then_some(pid),
            prior_front,
            "press_key.CGEvent",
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
                        crate::focus_arbiter::note_intentional();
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
                            crate::input::skylight::with_foreground_hid_activation(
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

        let changes = snapshot.detect_async().await;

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
    fn the_oracle_returns_on_the_first_changed_read() {
        let mut reads = 0;
        assert!(poll_until(
            std::time::Duration::from_secs(5),
            AX_ORACLE_POLL,
            || {
                reads += 1;
                reads == 2
            }
        ));
        assert_eq!(reads, 2, "no read after the change");
    }

    #[test]
    fn the_oracle_gives_up_at_its_bound() {
        let started = std::time::Instant::now();
        assert!(!poll_until(AX_ORACLE_WAIT, AX_ORACLE_POLL, || false));
        assert!(started.elapsed() >= AX_ORACLE_WAIT);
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
}

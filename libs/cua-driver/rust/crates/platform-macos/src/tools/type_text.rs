// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! type_text tool — matches the Swift reference TypeTextTool.swift.
//!
//! Inserts text via `AXSelectedText` attribute write — an atomic single-call
//! insertion at the current cursor position. This is the preferred path for
//! all standard Cocoa text views (NSTextField, NSTextView, WKWebView text
//! inputs in Safari, etc.) and is significantly faster than per-keystroke
//! CGEvent synthesis.
//!
//! For Chromium / Electron inputs that don't implement `kAXSelectedText`,
//! the tool falls back to character-by-character CGEvent keystrokes so the
//! caller doesn't need to detect the app type themselves.
//!
//! When the target pid belongs to a terminal emulator (Ghostty,
//! Terminal.app, iTerm2, Alacritty, kitty, WezTerm, Hyper, Warp — see
//! [`crate::terminal::TERMINAL_BUNDLE_IDS`]), the AX path is skipped
//! entirely: terminals expose `AXTextArea` for their grid but the
//! `AXSelectedText` write never reaches the pty, so the tool would
//! report success while the shell sees nothing. We go straight to
//! CGEvent key-event synthesis (`path: "key_events"`). kitty is the
//! exception in the background: it drops key events while it has no key
//! window but commits an `AXValue` write to the pty, so plain text goes
//! there (`path: "ax"`, see [`crate::terminal::AX_VALUE_INPUT_BUNDLE_IDS`]).
//!
//! Pass `delay_ms` when you explicitly need per-character pacing
//! (e.g., to trigger live-search debounce handlers).

use cua_driver_core::protocol::ToolResult;

use crate::apps;
use crate::ax::bindings::{
    ancestry, copy_range_attr, copy_string_attr, kAXErrorSuccess, set_range_attr, set_string_attr,
    AXUIElementRef, Ax,
};
use crate::ax::exact_target::{addressed_or_focused, focused_element_in_window};
use crate::events::{AxSignal, AxWait};
use crate::input::keyboard::KeyForwarder;
use crate::key_focus_guard::KEY_FOCUS;
use cua_driver_core::background_input::BackgroundRefusal;
use cua_driver_core::security_prompt::PromptInput;
use cua_driver_core::typed_text::{
    appends_prefix, await_typed_delivery, ax_insert_progress, reported_delivery, retype_from,
    TypedProgress, DELIVERY_DRAIN_TIMEOUT,
};

use super::action_common::{input_refusal, run_guarded, run_input};

fn key_forwarder_delivery_error(
    forwarder: Option<KeyForwarder>,
    foreground: bool,
    window_id: Option<u32>,
) -> Option<ToolResult> {
    let forwarder = forwarder?;
    if foreground && window_id.is_some() {
        return None;
    }
    let (message, code, reason) = match forwarder {
        KeyForwarder::ScreenSharing => (
            "Screen Sharing text input requires delivery_mode:\"foreground\" and window_id \
             so Cua Driver can deliver physical HID key transitions safely.",
            "SCREEN_SHARING_REQUIRES_FOREGROUND_HID",
            "Screen Sharing forwards physical keycodes; background PID-routed \
             Unicode events can corrupt guest text.",
        ),
        KeyForwarder::IosSimulator => (
            "iOS Simulator text input requires delivery_mode:\"foreground\" and window_id \
             so Cua Driver can deliver physical HID key transitions safely. In the \
             background, use set_value on the field's element_token, or press_key.",
            "IOS_SIMULATOR_REQUIRES_FOREGROUND_HID",
            "The iOS Simulator forwards physical keycodes; background PID-routed \
             Unicode events arrive as the A key.",
        ),
    };
    Some(
        ToolResult::error(message).with_structured(serde_json::json!({
            "code": code,
            "effect": "refused",
            "escalation": {
                "recommended": "foreground",
                "reason": reason,
                "requires": ["window_id"]
            }
        })),
    )
}

impl super::backend::Native {
    pub(super) async fn deliver_type_text(
        &self,
        input: cua_driver_core::os_backend::Input<Self, cua_driver_core::os_backend::Text>,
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
        let cua_driver_core::os_backend::Text {
            text,
            delay_ms,
            locked: locked_input,
        } = action;
        let delay_ms = delay_ms.unwrap_or(DEFAULT_DELAY_MS);
        if desktop {
            let delay_ms = delay_ms.min(200);
            if let Some(refusal) = synthesis_preflight(false, text.chars().count(), delay_ms) {
                return synthesis_refusal_result("hid", &refusal, AxAttempt::NotAttempted);
            }
            super::cursor_tools::position_desktop_keyboard_cursor(&self.state, &call).await;
            let prompt = call.prompt;
            let typed = run_input("desktop type_text", move || {
                crate::input::keyboard::type_text_global(prompt, &text, delay_ms)
            });
            return match typed.await {
                Ok(()) => cua_driver_core::os_backend::desktop_input_result(
                    "Typed text into the frontmost desktop application.",
                    "hid",
                ),
                Err(refusal) => refusal,
            };
        }
        let pid = pid as i32;
        let delivery_mode = call.delivery;
        let (element_index, window_id, element_guard) = resolved.into_parts(window_id);
        let window_id = match super::native_window_id(window_id) {
            Ok(window_id) => window_id,
            Err(error) => return error,
        };

        if let Some(error) = key_forwarder_delivery_error(
            crate::input::keyboard::key_forwarder_for_pid(pid),
            delivery_mode.is_foreground(),
            window_id,
        ) {
            return error;
        }

        let foreground = delivery_mode.is_foreground();
        let element_guard = element_guard.zip(element_index);
        let element = element_guard.as_ref().map(|(guard, _)| guard.as_ptr());

        // A background insert into a window must prove exact delivery before any
        // input, the px focus click included. Foreground delivery is the
        // caller's explicit last resort and is not gated here.
        let (keyboard_policy, under_lock) = match window_id {
            Some(wid) if !foreground => {
                match background_keyboard_policy(pid, wid, element, locked_input).await {
                    Ok(admitted) => admitted,
                    Err(refusal) => return refusal,
                }
            }
            _ => (BackgroundKeyboardPolicy::Allowed, false),
        };
        if let (Some((element, _)), Some(wid)) = (element_guard.as_ref(), window_id) {
            if let Some(refusal) =
                super::refuse_if_disabled(pid, wid, element, "type_text", foreground).await
            {
                return refusal;
            }
        }

        // The px form (x,y without an element_token) clicks the field first,
        // which gives a Chromium or Electron renderer the keyboard focus that
        // accessibility cannot, then types into the focused element.
        let pixel_focused = point.is_some();
        if let Some(point) = point {
            if let Some(wid) = window_id.filter(|_| under_lock) {
                return super::locked_pixel_refusal(pid, wid);
            }
            // The px form has no exact element for a semantic-only write.
            if let (BackgroundKeyboardPolicy::SemanticOnly(refusal), Some(wid)) =
                (&keyboard_policy, window_id)
            {
                return super::background_refusal_result(pid, wid, refusal);
            }
            let click = cua_driver_core::os_backend::FocusClick {
                pid: pid as u32,
                window_id: window_id.map(u64::from),
                point,
                parent: &call,
                native: false,
            };
            if let Err(refusal) = super::focus_by_pixel(&self.state, click, foreground, None).await
            {
                return refusal;
            }
        }

        let native_surface = || {
            classify_target_web_area(pid, element, window_id)
                == WebAreaClassification::NonWebContent
        };
        if let (Some(_), Some(wid), false) = (element, window_id, foreground || pixel_focused) {
            if crate::browser::is_electron(pid) && !native_surface() {
                return super::background_refusal_result(pid, wid, &electron_ax_refusal());
            }
        }

        // A Chromium browser's own text fields (the address bar) take an AX
        // insert as display text only: Return, background or foreground, does
        // not submit it, and background keystrokes never reach the browser.
        let chromium_native_field = !foreground
            && !pixel_focused
            && is_chromium_identity(&bundle_id_of(pid))
            && native_surface();
        if let Some(refusal) = chromium_native_field_submit_refusal(chromium_native_field, &text) {
            return match window_id {
                Some(wid) => super::background_refusal_result(pid, wid, &refusal),
                None => ToolResult::error(refusal.reason.clone()),
            };
        }

        if let (Some((element, _)), Some(wid)) = (element_guard.as_ref(), window_id) {
            super::cursor_tools::position_element_cursor(&self.state, &call, wid, element).await;
        }
        if element_guard.is_none() && !pixel_focused {
            super::cursor_tools::position_keyboard_cursor(&self.state, &call, window_id, None)
                .await;
        }

        // Typing can open autocomplete popovers or a "Save Password?" prompt, so
        // it runs guarded and the result names the windows it opened.
        let char_count = text.chars().count();
        let terminal = crate::terminal::is_terminal_pid(pid);
        let route = KeyboardRoute {
            delivery_mode,
            keyboard_policy,
            explicit_target: element.is_some() || pixel_focused,
            prompt: call.prompt,
            under_lock,
        };
        let mut windows = crate::windows::OnScreenWindows::default();
        let guarded_pid = (!foreground).then_some(pid);
        let (result, changes) = run_guarded(
            guarded_pid,
            KEY_FOCUS.prior(),
            "type_text.AXSelectedText",
            &mut windows,
            move || {
                let insert = Insert {
                    pid,
                    text: &text,
                    chars: char_count,
                    delay_ms,
                    element: element_guard.as_ref().map(|(guard, _)| guard.as_ptr()),
                    element_index: element_guard.as_ref().map(|(_, index)| *index),
                    window_id,
                    terminal,
                };
                type_text_blocking(&insert, route)
            },
        )
        .await;

        let outcome = match result {
            Ok(TypeTextDelivery::Typed(outcome)) => outcome,
            Ok(TypeTextDelivery::Refused(refusal)) => {
                let wid = window_id.expect("background refusals require a window target");
                return super::background_refusal_result(pid, wid, &refusal);
            }
            Ok(TypeTextDelivery::SynthesisRefused {
                path,
                refusal,
                ax_attempt,
            }) => return synthesis_refusal_result(path, &refusal, ax_attempt),
            Err(error) => return delivery_failed(pid, window_id, foreground, error),
        };
        let TypeTextOutcome {
            detail,
            path,
            verified,
            delivered_chars,
        } = outcome;
        if let Some(delivered) = delivered_chars.filter(|delivered| *delivered < char_count) {
            return ToolResult::error(format!(
                "type_text incomplete: delivered {delivered} of {char_count} character(s){detail}; \
                 retry only the remaining suffix"
            ))
            .with_structured(serde_json::json!({
                "code": "type_text_incomplete",
                "path": path,
                "effect": "partial",
                "requested_chars": char_count,
                "delivered_chars": delivered,
                "retryable": true,
                "retry_from_character": delivered,
            }));
        }

        // On web content AXValue is no evidence about the renderer: it can show
        // the new value while the DOM observed no edit. A browser's own chrome
        // has no AXWebArea ancestor and stays trusted.
        let web_echo = verified && target_in_web_area(pid, element, window_id);
        let unconfirmed = if verified && !web_echo {
            None
        } else if under_lock {
            Some(Unconfirmed::UnderLock)
        } else if terminal {
            Some(Unconfirmed::Terminal)
        } else if web_echo {
            Some(Unconfirmed::WebEcho {
                electron: crate::browser::is_electron(pid),
                pixel_focused,
            })
        } else if path == PATH_KEY_EVENTS_FG {
            Some(Unconfirmed::Foreground)
        } else {
            Some(Unconfirmed::Background)
        };
        let verified = unconfirmed.is_none();
        let mark = if verified {
            "✅ Inserted"
        } else {
            "📨 Sent (unverified)"
        };
        let mut message = format!("{mark} {char_count} char(s){detail}.");
        if let Some(reason) = unconfirmed {
            message.push_str(&reason.note());
        }
        if chromium_native_field && !under_lock && path == PATH_AX {
            message.push_str(CHROMIUM_NATIVE_FIELD_NOTE);
        }
        let mut structured = serde_json::json!({
            "path": path,
            "characters": char_count,
            "requested_chars": char_count,
            "verified": verified,
            "effect": if verified { "confirmed" } else { "unverifiable" },
        });
        if !web_echo && element.is_some_and(is_binding_target) {
            message.push_str(
                " The app takes this field's value at end-of-edit, which type_text does not \
                 deliver: press Tab or Return, or use set_value.",
            );
            structured["committed"] =
                serde_json::json!(cua_driver_contract::ActionCommit::Unproven.as_wire());
        }
        if let Some(delivered_chars) = delivered_chars {
            structured["delivered_chars"] = serde_json::json!(delivered_chars);
        }
        if let Some((recommended, reason)) = unconfirmed.and_then(Unconfirmed::escalation) {
            structured["escalation"] =
                serde_json::json!({ "recommended": recommended, "reason": reason });
        }
        if under_lock {
            structured["locked_input"] = true.into();
        }
        changes.result(message, structured)
    }
}

fn delivery_failed(
    pid: i32,
    window_id: Option<u32>,
    foreground: bool,
    error: anyhow::Error,
) -> ToolResult {
    input_refusal(&error)
        .or_else(|| {
            window_id.and_then(|wid| super::element_disabled_error(pid, wid, &error, foreground))
        })
        .unwrap_or_else(|| ToolResult::error(format!("type_text failed: {error}")))
}

// ── Blocking implementation ───────────────────────────────────────────────────

/// Which delivery path was taken. Surfaced as `structuredContent.path`
/// on success.
const PATH_AX: &str = "ax";
const PATH_KEY_EVENTS: &str = "key_events";
const PATH_KEY_EVENTS_FG: &str = "key_events_fg";

// The daemon transport has a 150-second reply deadline. Character synthesis
// is synchronous and costs at least one 8ms key-down gap plus either the
// requested delay or an 8ms key-up gap per character. Keep the complete
// scheduled synthesis sleeps + read-back estimate within 100 seconds, reserving
// 20 seconds for event construction/posting, routing, focus assistance,
// queueing, response serialization, and transport.
// Atomic AX writes are deliberately excluded: their cost does not scale per
// character and a single write remains the preferred route for large text.
const SYNTHESIS_BUDGET_MS: u64 = 100_000;
const KEY_DOWN_GAP_MS: u64 = crate::input::keyboard::DEFAULT_KEY_GAP.as_millis() as u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SynthesisRefusal {
    requested_chars: usize,
    estimated_duration_ms: u64,
    per_character_ms: u64,
    max_chunk_chars: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AxAttempt {
    NotAttempted,
    Rejected,
    Unchanged,
    Unverifiable,
}

impl AxAttempt {
    fn as_str(self) -> &'static str {
        match self {
            Self::NotAttempted => "not_attempted",
            Self::Rejected => "rejected",
            Self::Unchanged => "unchanged",
            Self::Unverifiable => "unverifiable",
        }
    }
}

/// What an AX write that did not read back as complete allows next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnlandedAxWrite {
    /// Nothing landed or the write was refused: type the text as keys.
    TypeKeys(AxAttempt),
    /// This many characters landed.
    Partial(usize),
    /// The field changed, but not to hold the text.
    Changed,
    /// The write may have landed where AX cannot see it yet: report it
    /// unverified and send no keys, which would insert the text again.
    MayHaveLanded,
}

/// Whether `bundle_id` is a Gecko browser, the one engine documented to accept
/// an `AXSelectedText` write and apply it before its `AXValue` shows it (#5383).
/// Chromium, Electron, Tauri and WebKit web views that leave `AXValue`
/// unchanged did not take the write, so their text still goes out as keys.
fn applies_write_before_axvalue_updates(bundle_id: &str) -> bool {
    const GECKO_BUNDLE_IDS: &[&str] = &[
        "app.zen-browser.zen",
        "net.waterfox.waterfox",
        "one.ablaze.floorp",
        "io.gitlab.librewolf-community",
        "org.torproject.torbrowser",
    ];
    bundle_id.starts_with("org.mozilla.") || GECKO_BUNDLE_IDS.contains(&bundle_id)
}

/// `progress` is `None` when the write was refused. `applies_late` is asked only
/// when the read-back shows nothing: whether that proves nothing, because the
/// target is a Gecko page that shows the write later.
fn unlanded_ax_write(
    progress: Option<TypedProgress>,
    applies_late: impl FnOnce() -> bool,
) -> UnlandedAxWrite {
    let attempt = match progress {
        None => return UnlandedAxWrite::TypeKeys(AxAttempt::Rejected),
        Some(TypedProgress::Partial(delivered)) => return UnlandedAxWrite::Partial(delivered),
        Some(TypedProgress::Changed | TypedProgress::Complete) => return UnlandedAxWrite::Changed,
        Some(TypedProgress::Unchanged) => AxAttempt::Unchanged,
        Some(TypedProgress::Unverifiable) => AxAttempt::Unverifiable,
    };
    if applies_late() {
        UnlandedAxWrite::MayHaveLanded
    } else {
        UnlandedAxWrite::TypeKeys(attempt)
    }
}

/// `physical` keys are HID events, which may need Shift down and up around each
/// character; PID-routed and desktop Unicode events are one key-down and one
/// key-up.
fn synthesis_preflight(
    physical: bool,
    requested_chars: usize,
    delay_ms: u64,
) -> Option<SynthesisRefusal> {
    let per_character_ms = if physical {
        24u64.saturating_add(delay_ms.max(8))
    } else {
        KEY_DOWN_GAP_MS.saturating_add(delay_ms.max(KEY_DOWN_GAP_MS))
    };
    let drain_ms = DELIVERY_DRAIN_TIMEOUT.as_millis() as u64;
    let estimated_duration_ms = (requested_chars as u64)
        .saturating_mul(per_character_ms)
        .saturating_add(drain_ms);
    if estimated_duration_ms <= SYNTHESIS_BUDGET_MS {
        return None;
    }
    let max_chunk_chars = SYNTHESIS_BUDGET_MS
        .saturating_sub(drain_ms)
        .checked_div(per_character_ms)
        .unwrap_or_default() as usize;
    Some(SynthesisRefusal {
        requested_chars,
        estimated_duration_ms,
        per_character_ms,
        max_chunk_chars,
    })
}

fn synthesis_refusal_result(
    path: &'static str,
    refusal: &SynthesisRefusal,
    ax_attempt: AxAttempt,
) -> ToolResult {
    let effect = if ax_attempt == AxAttempt::Unverifiable {
        "indeterminate"
    } else {
        "refused"
    };
    let retryable = ax_attempt != AxAttempt::Unverifiable;
    let escalation = if retryable {
        serde_json::json!({
            "recommended": "chunk",
            "reason": format!(
                "Character synthesis would exceed the bounded transport-safe budget. Retry in chunks of at most {} characters at this delay.",
                refusal.max_chunk_chars
            )
        })
    } else {
        serde_json::json!({
            "recommended": "get_window_state",
            "reason": "The atomic AX attempt could not be observed. Re-read the target before deciding whether any suffix remains; do not retry blindly."
        })
    };
    let mut structured = serde_json::json!({
        "code": "type_text_synthesis_budget_exceeded",
        "path": path,
        "effect": effect,
        "requested_chars": refusal.requested_chars,
        "estimated_duration_ms": refusal.estimated_duration_ms,
        "synthesis_budget_ms": SYNTHESIS_BUDGET_MS,
        "per_character_ms": refusal.per_character_ms,
        "max_chunk_chars": refusal.max_chunk_chars,
        "synthesized_chars": 0,
        "atomic_ax_effect": ax_attempt.as_str(),
        "retryable": retryable,
        "escalation": escalation,
    });
    if ax_attempt != AxAttempt::Unverifiable {
        structured["delivered_chars"] = serde_json::json!(0);
        structured["retry_from_character"] = serde_json::json!(0);
    }
    let message = if retryable {
        format!(
            "type_text refused character synthesis before emitting character events: {} characters require an estimated {}ms at {}ms per character, exceeding the {}ms budget; retry in chunks of at most {} characters",
            refusal.requested_chars,
            refusal.estimated_duration_ms,
            refusal.per_character_ms,
            SYNTHESIS_BUDGET_MS,
            refusal.max_chunk_chars,
        )
    } else {
        format!(
            "type_text did not synthesize character events because {} characters require an estimated {}ms, exceeding the {}ms budget; the preceding atomic AX attempt was unverifiable, so re-read the target before retrying",
            refusal.requested_chars, refusal.estimated_duration_ms, SYNTHESIS_BUDGET_MS,
        )
    };
    ToolResult::error(message).with_structured(structured)
}

/// Whether the addressed element takes its value at end-of-edit, which
/// `type_text` does not deliver.
fn is_binding_target(element: usize) -> bool {
    let read =
        |name| unsafe { copy_string_attr(element as AXUIElementRef, name) }.unwrap_or_default();
    super::set_value::is_binding_target_role(&read("AXRole"), &read("AXSubrole"))
}

/// Why an insert is reported unverified, which decides what to try next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unconfirmed {
    /// Sent while the screen is locked.
    UnderLock,
    /// A terminal may not echo what it reads (a password prompt).
    Terminal,
    /// Web content echoes `AXValue` whether or not the renderer took the input.
    WebEcho { electron: bool, pixel_focused: bool },
    /// Foreground keys that did not read back.
    Foreground,
    /// A background insert that did not read back.
    Background,
}

impl Unconfirmed {
    fn note(self) -> String {
        match self {
            Self::UnderLock => super::UNDER_LOCK_NOTE.to_owned(),
            Self::Terminal => " — a terminal may not echo what it reads (a password prompt), so \
                neither the screen nor a screenshot can confirm it; do not type the text again."
                .to_owned(),
            Self::WebEcho {
                electron,
                pixel_focused,
            } => {
                let next_step = if electron && pixel_focused {
                    "The pixel-focus rung already ran, so do not repeat it; verify the result \
                     via the screenshot."
                } else {
                    "Nothing confirmed that the text landed: check the screenshot before relying \
                     on it. For a browser tab use `browser_cdp` with Input.insertText, \
                     `set_value` on the field, or `press_key`; for an embedded web view, re-type \
                     with the px form (x,y)."
                };
                format!(
                    " — web-content surface (Chromium / WebKit / Electron): AXValue read-back is \
                     not independent proof that the renderer/DOM observed the input. {next_step}"
                )
            }
            Self::Foreground => " — driver could not confirm; verify via screenshot.".to_owned(),
            Self::Background => " — driver could not confirm the text landed; verify via \
                screenshot, and re-call with delivery_mode:\"foreground\" if it didn't."
                .to_owned(),
        }
    }

    /// The recommended next route and why. Web content never recommends the
    /// foreground: whether the renderer took the input does not depend on it.
    fn escalation(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::WebEcho {
                electron: true,
                pixel_focused: false,
            } => Some((
                "px",
                "Electron web view — AXValue read-back cannot prove that the renderer observed \
                 the input. Confirm via the screenshot; if it didn't land, re-type with the \
                 element px action (x,y to pixel-focus the field, then type).",
            )),
            Self::WebEcho {
                electron: false, ..
            } => Some((
                "page",
                "Browser web content: nothing confirmed that the DOM observed the input (AXValue \
                 read-back cannot prove it, and AX type_text on a contenteditable is racy). Check \
                 the screenshot. To be sure, drive the tab's DOM with get_browser_state then \
                 browser_cdp with Input.dispatchKeyEvent, or write a plain input with set_value, \
                 or send keys with press_key.",
            )),
            Self::Background => Some((
                "foreground",
                "background insert could not be confirmed — re-call with \
                 delivery_mode:\"foreground\" if a screenshot shows the text didn't land.",
            )),
            Self::UnderLock | Self::Terminal | Self::Foreground | Self::WebEcho { .. } => None,
        }
    }
}

/// Refusal for a background AX insert into Electron web content, or into an
/// element that could not be proven native.
fn electron_ax_refusal() -> BackgroundRefusal {
    BackgroundRefusal {
        code: "background_unavailable",
        reason: "The Electron AX target cannot establish a safe exact background text route on macOS because its ancestry is web content or could not be proven native; write the field with set_value(element_token, text), use the pixel-targeted type_text form (x,y), or retry with delivery_mode:\"foreground\" if the user allows the window to come forward."
            .to_owned(),
        advice: Some("px"),
    }
}

const CHROMIUM_NATIVE_FIELD_NOTE: &str = " This is a Chromium browser's own field (address \
     bar): it shows accessibility-inserted text but does not submit it on Return. To \
     navigate, re-type the URL ending in \\n with delivery_mode:\"foreground\", or open it \
     with launch_app {bundle_id, urls:[...]}.";

/// Refuse a background AX insert that is meant to submit (it contains a line
/// break) into a Chromium browser's native field. The insert would land as
/// display text, the line break would not submit it, and the caller would see
/// a success for a navigation that never happened (bench CDB-G04: nine
/// address-bar attempts in one trial, none of which loaded the page).
fn chromium_native_field_submit_refusal(
    chromium_native_field: bool,
    text: &str,
) -> Option<BackgroundRefusal> {
    if !chromium_native_field || !text.contains(['\n', '\r']) {
        return None;
    }
    Some(BackgroundRefusal {
        code: "browser_field_needs_keystrokes",
        reason: "A Chromium browser's own field (address bar) does not submit accessibility-inserted text, and background keystrokes do not reach the browser, so nothing was typed. Re-send the same type_text with delivery_mode:\"foreground\" (the driver activates the browser, keeps the field focus, types and presses Return), or open a URL with launch_app {bundle_id, urls:[...]}."
            .to_owned(),
        advice: Some("foreground"),
    })
}

/// Default `delay_ms`. Zero selects batched key events (see
/// `keyboard::type_text_while`); a positive value keeps per-character pacing.
const DEFAULT_DELAY_MS: u64 = 0;

/// Pace used to retype the undelivered tail when a batched send did not land.
const RETYPE_TAIL_DELAY_MS: u64 = 30;

/// How long kitty's echo of an AXValue insert is awaited. Only a focused
/// kitty shows it, so the wait is short.
const AX_VALUE_ECHO_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(300);

/// Keyboard-rung policy for one window-addressed background insert, decided
/// once by the pure exact-target core before any input is posted.
#[derive(Clone, Debug)]
enum BackgroundKeyboardPolicy {
    /// The full ladder may run: foreground requests, pid-only targets, and
    /// window targets whose exact keyboard delivery is proven (singleton
    /// same-pid destination).
    Allowed,
    /// Only the semantic AX write on the proven exact element may run. The
    /// process-scoped CGEvent rung is refused with this refusal — carried so
    /// the exact reason is returned if the AX write does not land.
    SemanticOnly(BackgroundRefusal),
}

/// Delivery envelope for `type_text_blocking`: either an actuator ran
/// (`Typed`), or the exact-target decision refused before any event was
/// posted (`Refused`) and the caller must return the structured refusal.
enum TypeTextDelivery {
    Typed(TypeTextOutcome),
    Refused(BackgroundRefusal),
    SynthesisRefused {
        path: &'static str,
        refusal: SynthesisRefusal,
        ax_attempt: AxAttempt,
    },
}

/// Decide the keyboard policy for a window-addressed background `type_text`,
/// and whether the keys go out under a lock. When keys are refused but the
/// caller addressed an exact element that a semantic AX write may reach, only
/// that write is allowed. Otherwise the refusal is returned and no input of any
/// kind, a px focus click included, may be sent.
async fn background_keyboard_policy(
    pid: i32,
    window_id: u32,
    element: Option<usize>,
    locked_input: bool,
) -> Result<(BackgroundKeyboardPolicy, bool), ToolResult> {
    use cua_driver_core::background_input::{
        decide_background_input, BackgroundAction, ExactWindowTarget,
    };
    // The exact window is made key for the key post, so a sibling window is
    // not ambiguous.
    let action = super::window_keyboard_action(BackgroundAction::InsertText);
    let refused =
        match super::gate_background_window(pid, window_id, element, action, locked_input, None)
            .await?
        {
            Ok(outcome) => return Ok((BackgroundKeyboardPolicy::Allowed, outcome.under_lock)),
            Err(refused) => refused,
        };
    let target = ExactWindowTarget { pid, window_id };
    if element.is_some()
        && decide_background_input(target, &refused.facts, BackgroundAction::AxSemantic)
            .is_execute()
    {
        Ok((
            BackgroundKeyboardPolicy::SemanticOnly(refused.refusal),
            false,
        ))
    } else {
        Err(refused.into())
    }
}

struct TypeTextOutcome {
    detail: String,
    path: &'static str,
    verified: bool,
    /// Exact when AX exposed the target value. `None` means delivery could not
    /// be observed, so the existing unverifiable contract remains in force.
    delivered_chars: Option<usize>,
}

fn foreground_settle_ms(pid: i32, frontmost_pid: Option<i32>) -> u64 {
    if frontmost_pid == Some(pid) {
        20
    } else {
        200
    }
}

/// True when the addressed (or focused) AX element sits inside a web-content
/// subtree — an `AXWebArea` ancestor. That covers every Chromium / WebKit /
/// Electron rendered surface (Chrome, Safari, Slack, VS Code, X's compose box…),
/// where an AX write is echoed back through `AXValue` while the renderer/DOM
/// never observes it — so an AX read-back "confirm" there is a shim echo. A
/// browser's OWN native chrome (address bar, toolbar) has no `AXWebArea`
/// ancestor, so it stays trusted. Walks a bounded ancestor chain and stops at
/// the window/app boundary.
pub(super) fn target_in_web_area(pid: i32, element: Option<usize>, window_id: Option<u32>) -> bool {
    web_readback_is_untrusted(classify_target_web_area(pid, element, window_id))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WebAreaClassification {
    WebContent,
    NonWebContent,
    Incomplete,
    WindowFocusUnavailable,
}

pub(super) fn web_readback_is_untrusted(classification: WebAreaClassification) -> bool {
    matches!(
        classification,
        WebAreaClassification::WebContent | WebAreaClassification::WindowFocusUnavailable
    )
}

pub(super) fn classify_target_web_area(
    pid: i32,
    element: Option<usize>,
    window_id: Option<u32>,
) -> WebAreaClassification {
    // A window-addressed request may only classify from the window's OWN focused
    // element: a pid-global focused element can belong to a same-process
    // sibling, and sibling state must never vouch for the target. When that
    // fails, fail closed: report web content (untrusted read-back) rather than
    // trusting an unproven surface.
    let Some(start) = addressed_or_focused(pid, window_id, element) else {
        return match window_id {
            Some(_) => WebAreaClassification::WindowFocusUnavailable,
            None => WebAreaClassification::NonWebContent,
        };
    };
    for node in unsafe { ancestry(*start, 40) } {
        match unsafe { copy_string_attr(*node, "AXRole") }.as_deref() {
            Some("AXWebArea") => return WebAreaClassification::WebContent,
            // No web area lives above the window/app root — stop.
            Some("AXWindow" | "AXApplication") => return WebAreaClassification::NonWebContent,
            None => break,
            _ => {}
        }
    }
    WebAreaClassification::Incomplete
}

/// True when the window's own focused element is an editable field that sits
/// OUTSIDE the page's `AXWebArea` — the browser's native chrome (omnibox,
/// find bar). A paste or typed chord aimed at "the page" would land there.
/// Conservative: unknown focus, a non-editable role, or any AX failure is
/// `false`, so an unprobeable browser is never refused.
pub(super) fn window_focus_is_browser_chrome_field(pid: i32, window_id: u32) -> bool {
    let role = focused_element_in_window(pid, window_id)
        .and_then(|element| unsafe { copy_string_attr(*element, "AXRole") });
    if !matches!(
        role.as_deref(),
        Some("AXTextField" | "AXComboBox" | "AXSearchField")
    ) {
        return false;
    }
    matches!(
        classify_target_web_area(pid, None, Some(window_id)),
        WebAreaClassification::NonWebContent
    )
}

/// Whether `pid` is a web browser whose omnibox and pages the foreground
/// typing rung must activate fully (see the browser branch of the rung).
pub(super) fn is_browser_pid(pid: i32) -> bool {
    let bundle_id = apps::bundle_id_for_pid(pid).unwrap_or_default();
    bundle_id == "com.apple.Safari" || is_chromium_identity(&bundle_id)
}

/// Whether `pid` runs a Chromium renderer: a Chrome-family browser or an
/// Electron app.
pub(super) fn is_chromium_embedder(pid: i32) -> bool {
    let bundle_id = apps::bundle_id_for_pid(pid).unwrap_or_default();
    crate::browser::platform::is_chromium("", &bundle_id) || crate::browser::is_electron(pid)
}

/// Whether keys must carry one Unicode character per event pair even without a
/// delay. A Chromium browser that is not in front drops multi-UTF-16-unit
/// `insertText:` batches (`ImeCommitText` in `RenderWidgetHostViewCocoa`),
/// while single characters are forwarded as `kChar` events and land.
///
/// Characters always travel as Unicode strings on key code 0, never as bare
/// virtual key codes, so an active input method does not convert them.
fn needs_single_characters(
    bundle_id: &str,
    terminal: bool,
    frontmost: impl FnOnce() -> bool,
) -> bool {
    !terminal && is_chromium_identity(bundle_id) && !frontmost()
}

/// Post `text` to `pid` as pid-routed Unicode keys, batched when `delay_ms` is
/// zero and the app (`bundle_id`) takes batches. Returns how many characters
/// went out and whether they were batched.
pub(super) fn post_unicode_keys(
    pid: i32,
    window: Option<u32>,
    bundle_id: &str,
    terminal: bool,
    text: &str,
    delay_ms: u64,
    may_send: impl FnMut() -> bool,
) -> anyhow::Result<(usize, bool)> {
    // Read the front right before posting, after any foreground settle.
    let frontmost = || {
        window
            .and_then(|wid| crate::input::skylight::front_process_matches(pid, wid))
            .unwrap_or_else(|| apps::frontmost_pid_fresh() == Some(pid))
    };
    if needs_single_characters(bundle_id, terminal, frontmost) {
        crate::input::keyboard::type_text_while_chars(pid, text, delay_ms, may_send)
            .map(|sent| (sent, false))
    } else {
        crate::input::keyboard::type_text_while(pid, text, delay_ms, may_send)
            .map(|sent| (sent, delay_ms == 0))
    }
}

pub(crate) fn is_chromium_identity(bundle_id: &str) -> bool {
    bundle_id
        .to_ascii_lowercase()
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|token| {
            matches!(
                token,
                "chrome" | "chromium" | "brave" | "edgemac" | "vivaldi" | "opera" | "thorium"
            )
        })
}

const SELECTED_RANGE: &str = "AXSelectedTextRange";

/// After an activation, wait until WindowServer has kept `window_id`'s
/// process front for `stable` (see [`front_hold`]), bounded by
/// [`FRONT_SETTLE_TIMEOUT`]. Returns whether it settled.
fn await_front_settled(pid: i32, window_id: u32, stable: std::time::Duration) -> bool {
    // The app announces its activation before the previous one can take the
    // front back, so a notice only wakes the read and never shortens the hold.
    let signals = &[
        AxSignal::Activated,
        AxSignal::Deactivated,
        AxSignal::KeyWindow,
    ];
    AxWait::arm(pid, signals)
        .until_unbroken(FRONT_SETTLE_TIMEOUT, stable, || {
            (crate::input::skylight::front_process_matches(pid, window_id) == Some(true))
                .then_some(())
        })
        .is_some()
}

/// How long the front must hold after an activation. A window that was front
/// already has no previous app about to take the front back, so one read that
/// it still is suffices. A `confirmed` activation has already held for the
/// `bring_to_front` settle; an unconfirmed one gets the full hold.
fn front_hold(already_front: bool, confirmed: bool) -> std::time::Duration {
    std::time::Duration::from_millis(match (already_front, confirmed) {
        (true, true) => 0,
        (false, true) => 100,
        (_, false) => 250,
    })
}

const FRONT_SETTLE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);

/// Types the insert's text as pid-routed Unicode keys at the insertion point,
/// then reads it back. Returns whether the read-back confirmed it, and how much
/// landed when that is known. It never clears an existing value: `type_text`
/// inserts, and a second run would insert again.
///
/// With `exact_keys_window`, no key is sent while another window of the app
/// holds the focus, since the pid-routed keys would reach it instead. A send
/// stopped that way is an error that says whether part of the text went out.
fn type_keys_verified(
    insert: &Insert,
    before: Option<&str>,
    exact_keys_window: Option<u32>,
) -> anyhow::Result<(bool, Option<usize>)> {
    let &Insert {
        pid,
        text,
        window_id,
        terminal,
        ..
    } = insert;
    let bundle_id = bundle_id_of(pid);
    // Returns how many characters went out and whether they were batched.
    let send = |text: &str, delay_ms: u64| {
        let window = exact_keys_window.or(window_id);
        // A sheet the Open and Save Panel Service draws takes the keys in that
        // process, while AX focus and read-back stay with the host.
        let sheet_only = exact_keys_window.is_none();
        if let Some(route) = crate::windows::PanelRoute::find(pid, window, sheet_only) {
            let holds = || route.holds(pid, window);
            return crate::input::keyboard::type_text_while(route.recipient, text, delay_ms, holds)
                .map(|sent| (sent, delay_ms == 0));
        }
        let may_send = || {
            exact_keys_window
                .is_none_or(|wid| !crate::input::skylight::sibling_window_focused(pid, wid))
        };
        post_unicode_keys(pid, window, &bundle_id, terminal, text, delay_ms, may_send)
    };
    let stopped = |sent: usize, total: usize, started: bool| {
        exact_keys_window
            .filter(|_| sent < total)
            .map(|wid| crate::input::skylight::sibling_focus_refusal(pid, wid, started))
    };
    // CGEvent posting is asynchronous: Chromium can acknowledge the post while a
    // long tail is still queued. Poll until the whole text shows, and report the
    // exact count when only part of it does.
    let read_back = |web: &dyn Fn() -> bool| {
        await_typed_delivery(
            before,
            text,
            terminal,
            std::time::Instant::now() + DELIVERY_DRAIN_TIMEOUT,
            || insert.read_value(),
            web,
        )
    };

    insert.focus()?;
    let (sent, batched) = send(text, insert.delay_ms)?;
    if let Some(error) = stopped(sent, insert.chars, sent > 0) {
        return Err(error);
    }
    let outcome = read_back(&|| insert.in_web_area());
    // An app that reads only the first character of a multi-character event
    // took part of a batch: send the rest one paced key at a time. Web content
    // and terminals never take this branch, because their read-back cannot
    // prove how much landed and a retype could duplicate text.
    let retype = batched
        .then(|| retype_from(outcome, insert.chars, terminal, || insert.in_web_area()))
        .flatten();
    let Some(done) = retype else {
        return Ok(reported_delivery(outcome, terminal));
    };
    if !appends_prefix(before, insert.read_value().as_deref(), text, done) {
        return Ok((false, None));
    }
    // The first batch already went out, so lost focus reports the partial
    // delivery instead of a refusal.
    if insert.focus().is_err() {
        return Ok(outcome);
    }
    let tail: String = text.chars().skip(done).collect();
    let (sent, _) = send(&tail, RETYPE_TAIL_DELAY_MS)?;
    if let Some(error) = stopped(sent, insert.chars - done, true) {
        return Err(error);
    }
    Ok(read_back(&|| false))
}

/// One text insert: what to type and where.
#[derive(Clone, Copy)]
struct Insert<'a> {
    pid: i32,
    text: &'a str,
    /// Characters in `text`.
    chars: usize,
    delay_ms: u64,
    /// The addressed element, else the focused one is meant.
    element: Option<usize>,
    /// The addressed element's row in the snapshot, for messages.
    element_index: Option<usize>,
    window_id: Option<u32>,
    /// `pid` is a terminal emulator, which drops AX inserts.
    terminal: bool,
}

impl Insert<'_> {
    /// The target field's `AXValue`. Without an addressed element the focused
    /// one is read, and with a window only when it provably belongs to that
    /// window: a sibling window's field is no evidence about this target.
    fn read_value(&self) -> Option<String> {
        let element = addressed_or_focused(self.pid, self.window_id, self.element)?;
        unsafe { copy_string_attr(*element, "AXValue") }
    }

    fn in_web_area(&self) -> bool {
        target_in_web_area(self.pid, self.element, self.window_id)
    }

    /// Focus the addressed element and confirm it took the focus. Keys go to
    /// whatever holds the app's keyboard focus, so a target that cannot take it
    /// (a toolbar button) is refused before any key is posted. The write is
    /// repeated for up to 200 ms, since AppKit can install the window's
    /// remembered first responder over it.
    fn focus(&self) -> anyhow::Result<()> {
        crate::input::ax_actions::with_confirmed_key_focus(
            self.pid,
            self.element,
            |ptr| {
                let _ = crate::input::ax_actions::focus_element(ptr);
                Ok(())
            },
            |ptr| crate::input::ax_actions::element_has_keyboard_focus(self.pid, ptr),
            || Ok(()),
        )
    }

    /// The refusal when typing the text as keys would outlast the transport.
    fn over_budget(
        &self,
        physical: bool,
        path: &'static str,
        ax_attempt: AxAttempt,
    ) -> Option<TypeTextDelivery> {
        let refusal = synthesis_preflight(physical, self.chars, self.delay_ms)?;
        Some(TypeTextDelivery::SynthesisRefused {
            path,
            refusal,
            ax_attempt,
        })
    }

    /// The outcome of pid-routed keys that `(verified, delivered)` describes.
    fn keys_outcome(&self, (verified, delivered_chars): (bool, Option<usize>)) -> TypeTextOutcome {
        let terminal = if self.terminal {
            "terminal emulator, "
        } else {
            ""
        };
        TypeTextOutcome {
            detail: format!(" via CGEvent ({terminal}{}ms delay)", self.delay_ms),
            path: PATH_KEY_EVENTS,
            verified,
            delivered_chars,
        }
    }
}

/// How the call may deliver its text.
struct KeyboardRoute {
    delivery_mode: super::DeliveryMode,
    keyboard_policy: BackgroundKeyboardPolicy,
    /// The caller chose where the text goes: an `element_token`, or `x,y`
    /// that pixel-focused a field first.
    explicit_target: bool,
    /// Whether keys may reach an OS security or consent prompt.
    prompt: PromptInput,
    /// The session is locked and the caller passed `locked_input`: the keys go
    /// to the app's key window as it was, with no key-window records and no
    /// focused element to read.
    under_lock: bool,
}

/// Runs the insert.
///
/// - Background: an AX insert with read-back, then CGEvent keys with read-back
///   when it did not land. Never fronts.
/// - Foreground, the caller's explicit last resort: front the window, type at
///   the cursor, restore, read back.
fn type_text_blocking(insert: &Insert, route: KeyboardRoute) -> anyhow::Result<TypeTextDelivery> {
    let &Insert { pid, window_id, .. } = insert;
    if let Some(wid) = window_id.filter(|_| route.under_lock) {
        return type_text_under_lock(insert, wid);
    }
    if route.delivery_mode.is_foreground() {
        return type_in_foreground(insert, route.prompt);
    }
    if insert.terminal {
        // kitty takes plain text as an AXValue write, which needs no key window.
        // Only a write AX refused outright continues to the keys.
        if crate::terminal::takes_ax_value_input(&bundle_id_of(pid), insert.text) {
            let view = unsafe { kitty_text_view(insert) };
            let typed = view.and_then(|view| {
                kitty_delivery(
                    &AxWait::arm(pid, &[AxSignal::Value]),
                    || unsafe { copy_string_attr(*view, "AXValue") },
                    || unsafe { set_string_attr(*view, "AXValue", insert.text) },
                    insert.text,
                )
            });
            if let Some(outcome) = typed {
                return Ok(TypeTextDelivery::Typed(outcome));
            }
        }
        // A terminal has no other AX route, so both refusals come before any
        // read of the target.
        if let BackgroundKeyboardPolicy::SemanticOnly(refusal) = route.keyboard_policy {
            return Ok(TypeTextDelivery::Refused(refusal));
        }
        if let Some(refused) = insert.over_budget(false, PATH_KEY_EVENTS, AxAttempt::NotAttempted) {
            return Ok(refused);
        }
    }
    // Make the window the app's key window, proven by re-reading the app's
    // focused window, before the focused element is read or any key is posted
    // (CUA-1767: with Find & Replace open the keys went into its Find field).
    let scope = match route.keyboard_policy {
        BackgroundKeyboardPolicy::Allowed => match super::key_scope(pid, window_id) {
            Ok(scope) => scope,
            Err(reason) => {
                return Ok(TypeTextDelivery::Refused(BackgroundRefusal {
                    code: super::WINDOW_NOT_KEY,
                    reason,
                    advice: Some("foreground"),
                }))
            }
        },
        BackgroundKeyboardPolicy::SemanticOnly(_) => None,
    };
    let delivery = type_in_background(
        insert,
        route.keyboard_policy,
        route.explicit_target,
        scope.is_some(),
    );
    drop(scope);
    delivery
}

/// `locked_input` under a lock: pid-routed keys only, with no AX write or
/// read-back, each chunk sent only while [`super::locked_keys_may_send`] holds.
/// The keys reach the app's key window as it was before the lock.
fn type_text_under_lock(insert: &Insert, window_id: u32) -> anyhow::Result<TypeTextDelivery> {
    if let Some(refused) = insert.over_budget(false, PATH_KEY_EVENTS, AxAttempt::NotAttempted) {
        return Ok(refused);
    }
    let &Insert { pid, text, .. } = insert;
    let sent = crate::input::keyboard::type_text_while(pid, text, insert.delay_ms, || {
        super::locked_keys_may_send(pid, window_id)
    })?;
    if sent < insert.chars {
        anyhow::bail!(
            "sent {sent} of {} characters: {}",
            insert.chars,
            super::LOCKED_KEYS_STOPPED
        );
    }
    Ok(TypeTextDelivery::Typed(insert.keys_outcome((false, None))))
}

/// Whether the app's own notices and reads show when its typing target is ready
/// for keys. A page's focus lives in a renderer process that takes the
/// activation later than the app reports it, and says nothing when it did.
fn reports_focus_in_process(pid: i32, element: Option<usize>, window_id: Option<u32>) -> bool {
    !is_browser_pid(pid)
        && !is_chromium_embedder(pid)
        && classify_target_web_area(pid, element, window_id) == WebAreaClassification::NonWebContent
}

/// Fronts the window, types and restores the user's app.
fn type_in_foreground(insert: &Insert, prompt: PromptInput) -> anyhow::Result<TypeTextDelivery> {
    let &Insert {
        pid,
        text,
        delay_ms,
        element,
        window_id,
        ..
    } = insert;
    let forwards_keys = crate::input::keyboard::key_forwarder_for_pid(pid).is_some();
    // Claim the `_fg` path only for keys typed while the window was in front.
    let path = |fronted| {
        if fronted {
            PATH_KEY_EVENTS_FG
        } else {
            PATH_KEY_EVENTS
        }
    };
    let planned = path(window_id.is_some());
    if let Some(refused) = insert.over_budget(forwards_keys, planned, AxAttempt::NotAttempted) {
        return Ok(refused);
    }
    let before = insert.read_value();
    let front = apps::frontmost_pid();
    let settle = std::time::Duration::from_millis(foreground_settle_ms(pid, front));
    // Armed before the window comes to the front. An app that is there already
    // announces only the focus.
    let fronting = AxWait::arm(
        pid,
        if front == Some(pid) {
            &[AxSignal::FocusedElement]
        } else {
            &[AxSignal::Activated]
        },
    );
    // Runs once the window is in front. The caller's early AXEnabled read
    // skips an app in the background, so read it again here. The surface is not
    // ready for input for a few tens of ms even then, and the first character is
    // lost without the settle, during which AppKit can move the focus again.
    let prepare = || {
        if let Some(ptr) = element {
            crate::input::ax_actions::ensure_ax_action_enabled_after_activation(
                pid,
                ptr,
                "type_text",
            )?;
        }
        insert.focus()?;
        if reports_focus_in_process(pid, element, window_id) {
            // The app announced its activation, and its main thread answers
            // these reads, so AppKit is done moving the focus.
            fronting.until_held(settle, settle, || {
                super::popup::app_counts_itself_active(pid)
                    && element.is_none_or(|ptr| {
                        crate::input::ax_actions::element_has_keyboard_focus(pid, ptr)
                    })
            });
        } else {
            std::thread::sleep(settle);
        }
        insert.focus()
    };
    let type_keys = |window| type_keys_verified(insert, before.as_deref(), window);

    let ((verified, delivered_chars), fronted) = match window_id {
        None => {
            prepare()?;
            (type_keys(None)?, false)
        }
        // Screen Sharing and the iOS Simulator forward physical key codes to
        // the guest. PID-routed Unicode events all carry keycode 0 (the A key),
        // so these get HID keys while the exact target is in front.
        Some(wid) if forwards_keys => {
            crate::input::skylight::with_foreground_hid_activation_prepared(
                pid,
                wid,
                prepare,
                || crate::input::keyboard::type_text_physical_global(prompt, text, delay_ms),
            )?;
            ((false, None), true)
        }
        Some(wid) => {
            let browser =
                is_browser_pid(pid).then(|| BrowserActivation::enter(pid, wid, element.is_none()));
            let mut delivery = (false, None);
            let fronted = crate::input::skylight::with_foreground_assist_prepared(
                pid,
                wid,
                || {
                    if let Some(browser) = &browser {
                        browser.refocus_field();
                    } else if crate::input::skylight::sibling_window_focused(pid, wid) {
                        // Making the window key alone can leave a sibling
                        // document focused.
                        crate::input::skylight::focus_exact_window(pid, wid);
                    }
                    prepare()
                },
                || {
                    delivery = type_keys(Some(wid))?;
                    Ok(())
                },
            );
            drop(browser);
            (delivery, fronted?)
        }
    };
    Ok(TypeTextDelivery::Typed(TypeTextOutcome {
        detail: format!(" via foreground keystrokes ({delay_ms}ms delay)"),
        path: path(fronted),
        verified,
        delivered_chars,
    }))
}

/// A browser activated as `bring_to_front` does, for typing into the field that
/// had the focus. Drop asks the previous app to take activation back.
///
/// A SkyLight front alone is not a Cocoa activation: the omnibox suggestion
/// window hands the front back to the previous app and the rest of the string
/// is lost. A Cocoa activation re-installs the window's remembered first
/// responder (the page), so keys typed after it miss the omnibox. The focused
/// field and its selection are therefore remembered and restored.
struct BrowserActivation {
    previous_pid: Option<i32>,
    field: Option<Ax>,
    selection: Option<(isize, isize)>,
}

impl BrowserActivation {
    fn enter(pid: i32, window_id: u32, keep_focused_field: bool) -> Self {
        let field = keep_focused_field
            .then(|| focused_element_in_window(pid, window_id))
            .flatten();
        let selection = field
            .as_ref()
            .and_then(|field| unsafe { copy_range_attr(**field, SELECTED_RANGE) });
        let activation = Self {
            previous_pid: KEY_FOCUS.prior().filter(|previous| *previous != pid),
            field,
            selection,
        };
        if !cua_driver_core::desktop_state::DesktopMode::foreground() {
            let already_front = crate::input::skylight::front_process_matches(pid, window_id)
                == Some(true)
                && crate::ax::bindings::focused_window_id_of_pid(pid)
                    .is_some_and(|window| window.own == window_id);
            let confirmed = super::bring_to_front::activate_exact_window_blocking(pid, window_id);
            await_front_settled(pid, window_id, front_hold(already_front, confirmed));
        }
        activation
    }

    fn refocus_field(&self) {
        let Some(field) = &self.field else { return };
        let _ = crate::input::ax_actions::focus_element(**field as usize);
        if let Some((location, length)) = self.selection {
            unsafe { set_range_attr(**field, SELECTED_RANGE, location, length) };
        }
    }
}

impl Drop for BrowserActivation {
    fn drop(&mut self) {
        if let Some(previous_pid) = self.previous_pid {
            super::bring_to_front::reactivate_application(previous_pid);
        }
    }
}

/// The background ladder: an AX insert, then keys when it did not land.
fn type_in_background(
    insert: &Insert,
    policy: BackgroundKeyboardPolicy,
    explicit_target: bool,
    key_window_confirmed: bool,
) -> anyhow::Result<TypeTextDelivery> {
    let before = insert.read_value();
    let mut ax_attempt = AxAttempt::NotAttempted;
    if !insert.terminal {
        let target = match ax_insert_target(insert, explicit_target, key_window_confirmed) {
            Ok(target) => target,
            Err(refusal) => return Ok(TypeTextDelivery::Refused(refusal)),
        };
        if let Some(element) = target {
            // Return is a pid-routed key, which a semantic-only call may not send.
            let may_send_return = matches!(policy, BackgroundKeyboardPolicy::Allowed);
            match ax_insert(insert, *element, before.as_deref(), may_send_return)? {
                AxInsert::Done(outcome) => return Ok(TypeTextDelivery::Typed(outcome)),
                AxInsert::TypeKeys(attempt) => ax_attempt = attempt,
            }
        }
    }
    // The process-scoped keys could reach a sibling window.
    if let BackgroundKeyboardPolicy::SemanticOnly(refusal) = policy {
        return Ok(TypeTextDelivery::Refused(refusal));
    }
    if let Some(refused) = insert.over_budget(false, PATH_KEY_EVENTS, ax_attempt) {
        return Ok(refused);
    }
    // Never clear here: that would violate insert-at-cursor semantics.
    let typed = type_keys_verified(insert, before.as_deref(), None)?;
    Ok(TypeTextDelivery::Typed(insert.keys_outcome(typed)))
}

/// The element an AX insert writes to, or `None` when only keys can deliver.
///
/// Untargeted text goes to whatever the window has focused. When that is not a
/// text input (a Finder list, say), keys do not type: they drive the view, and
/// Finder's type-to-select once moved the selection so that the next Return
/// renamed the wrong file. Such a call is refused before anything is sent.
fn ax_insert_target(
    insert: &Insert,
    explicit_target: bool,
    key_window_confirmed: bool,
) -> Result<Option<Ax>, BackgroundRefusal> {
    let &Insert { pid, window_id, .. } = insert;
    let target = addressed_or_focused(pid, window_id, insert.element);
    if !explicit_target && window_id.is_some() {
        // A sheet the Open and Save Panel Service draws has its field in that
        // process, so the service's focus counts, not the app's.
        if crate::windows::PanelRoute::find(pid, window_id, true)
            .is_some_and(|route| panel_focus_may_take_text(route.recipient))
        {
            return Ok(None);
        }
        let bundle_id = bundle_id_of(pid);
        let Some(element) = &target else {
            // The window is the confirmed key window but reports no focus: post
            // the keys to it, as press_key does.
            return unfocused_window_accepts_keys(key_window_confirmed, &bundle_id)
                .then_some(None)
                .ok_or_else(|| no_focused_text_input_refusal(false));
        };
        let role = unsafe { copy_string_attr(**element, "AXRole") }.unwrap_or_default();
        if !unsafe { focused_accepts_text(**element, &role) } {
            // A canvas window has no AX insertion target; keep its caret.
            if role == "AXWindow"
                && unsafe {
                    canvas_window_accepts_keys(key_window_confirmed, &bundle_id, **element)
                }
            {
                return Ok(None);
            }
            if !editor_surface_accepts_keys(&role, &bundle_id)
                && !target_in_web_area(pid, Some(**element as usize), window_id)
            {
                return Err(no_focused_text_input_refusal(true));
            }
        }
    }
    Ok(target
        .filter(|_| ax_selected_text_insert_is_safe(crate::input::pointer_toolkit::detect(pid))))
}

/// What an `AXSelectedText` insert left to do.
enum AxInsert {
    /// Report this outcome; keys could insert the text a second time.
    Done(TypeTextOutcome),
    /// Nothing landed: type the text as keys.
    TypeKeys(AxAttempt),
}

fn ax_insert(
    insert: &Insert,
    element: AXUIElementRef,
    before: Option<&str>,
    may_send_return: bool,
) -> anyhow::Result<AxInsert> {
    let &Insert { pid, text, .. } = insert;
    let read = |name| unsafe { copy_string_attr(element, name) };
    let role = read("AXRole").unwrap_or_default();
    let title = read("AXTitle").unwrap_or_default();
    let index = insert
        .element_index
        .map(|index| format!(" [{index}]"))
        .unwrap_or_default();
    let target = format!("{index} {role} \"{title}\"");
    let submit_line = may_send_return
        .then(|| single_line_submit_body(&role, text))
        .flatten();
    let line = submit_line.unwrap_or(text);
    // What a full insert of the line must leave in the field, from the value
    // and selection read just before the write.
    let pre_write = submit_line.and_then(|_| read("AXValue"));
    let selection = unsafe { selected_range(element) };
    let expected = pre_write.as_deref().and_then(|value| {
        let (location, length) = selection?;
        replace_utf16_range(value, location, length, line)
    });

    let err = unsafe { set_string_attr(element, "AXSelectedText", line) };
    let after = read("AXValue");
    let selection_was_empty = selection.is_some_and(|(_, length)| length == 0);
    let progress = (err == kAXErrorSuccess)
        .then(|| ax_insert_progress(before, after.as_deref(), line, selection_was_empty));
    let unverified = |detail, delivered_chars| {
        Ok(AxInsert::Done(TypeTextOutcome {
            detail,
            path: PATH_AX,
            verified: false,
            delivered_chars,
        }))
    };

    if progress == Some(TypedProgress::Complete) {
        // An AX insert bypasses NSTextView's edit model, so a document is not
        // marked edited and would never save the new text (DS-07).
        let document =
            unsafe { crate::document_edit::ensure_marked_after_ax_write(pid, element, false) };
        let mut submitted = "";
        if submit_line.is_some() {
            // Return reaches whichever field has focus, so it goes out only when
            // the read-back proves the whole line landed and the field is focused.
            let landed = submit_read_back_matches(
                pre_write.as_deref(),
                expected.as_deref(),
                after.as_deref(),
            );
            let focused = landed && {
                let _ = crate::input::ax_actions::focus_element(element as usize);
                crate::input::ax_actions::element_has_keyboard_focus(pid, element as usize)
            };
            if !focused {
                let reason = if landed {
                    "the field does not hold keyboard focus"
                } else {
                    "the field did not read back the inserted line"
                };
                return unverified(
                    format!(" into{target}; Return was not sent because {reason}"),
                    landed.then(|| line.chars().count()),
                );
            }
            crate::input::keyboard::type_text_with_delay(pid, "\n", 0)?;
            submitted = ", then pressed Return";
        }
        return Ok(AxInsert::Done(TypeTextOutcome {
            detail: format!(
                " into{target}{}{submitted}",
                document.note().trim_end_matches('.')
            ),
            path: PATH_AX,
            verified: true,
            delivered_chars: Some(insert.chars),
        }));
    }
    // Part of the line may have landed, so typing it again as keys (with its
    // Return) could submit a mangled value.
    if submit_line.is_some()
        && progress.is_some()
        && !write_left_field_untouched(pre_write.as_deref(), after.as_deref())
    {
        return unverified(
            format!(
                " via AX write into{target}, which did not read back the inserted line; Return \
                 was not sent"
            ),
            None,
        );
    }
    let applies_late = || {
        target_in_web_area(pid, Some(element as usize), insert.window_id)
            && applies_write_before_axvalue_updates(&bundle_id_of(pid))
    };
    match unlanded_ax_write(progress, applies_late) {
        UnlandedAxWrite::TypeKeys(attempt) => {
            tracing::debug!("AX write did not land for{target} (err={err}); typing keys");
            Ok(AxInsert::TypeKeys(attempt))
        }
        UnlandedAxWrite::Partial(delivered) => unverified(
            format!(" via partial AX write into{target}"),
            Some(delivered),
        ),
        UnlandedAxWrite::Changed => unverified(format!(" via AX write into{target}"), None),
        UnlandedAxWrite::MayHaveLanded => {
            let return_note = if submit_line.is_some() {
                "; Return was not sent"
            } else {
                ""
            };
            unverified(
                format!(
                    " via AX write into{target}, which the page accepted but has not read back \
                     yet, so it was not typed again as keys{return_note}; read the field before \
                     retrying"
                ),
                None,
            )
        }
    }
}

/// Background text for kitty: an `AXValue` write on its text view, which kitty
/// commits to the pty as typed text with no key window. `None` when AX refused
/// the write outright, so the text may go out as keys. An error that could
/// follow an applied write (a messaging timeout) reports the text as unverified,
/// since keys would type it twice. `wait` is armed for kitty's value.
fn kitty_delivery(
    wait: &AxWait,
    value: impl Fn() -> Option<String>,
    write: impl FnOnce() -> crate::ax::bindings::AXError,
    text: &str,
) -> Option<TypeTextOutcome> {
    let before = value();
    let err = write();
    if ax_value_write_refused(err) {
        return None;
    }
    // Only a completed write over a readable line can be confirmed: after an
    // indeterminate error, or from a blank line, kitty gaining focus can
    // expose a line that already held the text, so no read-back is awaited.
    let confirmable =
        err == kAXErrorSuccess && before.as_deref().is_some_and(|before| !before.is_empty());
    let landed = confirmable
        && wait
            .until(AX_VALUE_ECHO_TIMEOUT, |_| {
                ax_value_insert_landed(before.as_deref(), value().as_deref(), text).then_some(())
            })
            .is_some();
    Some(TypeTextOutcome {
        detail: " via AXValue (kitty commits it to the terminal as typed text)".to_string(),
        path: PATH_AX,
        verified: landed,
        delivered_chars: landed.then(|| text.chars().count()),
    })
}

/// Whether AX refused an attribute write before the app could apply it.
fn ax_value_write_refused(err: crate::ax::bindings::AXError) -> bool {
    use crate::ax::bindings::{
        kAXErrorAPIDisabled, kAXErrorAttributeUnsupported, kAXErrorIllegalArgument,
        kAXErrorInvalidUIElement,
    };
    [
        kAXErrorAttributeUnsupported,
        kAXErrorIllegalArgument,
        kAXErrorInvalidUIElement,
        kAXErrorAPIDisabled,
    ]
    .contains(&err)
}

/// kitty's `AXValue` is the text around its cursor, and only while kitty is
/// focused: the insert landed when that text, readable before the write, now
/// holds one more copy of it. A blank value before proves nothing, since
/// kitty gaining focus can expose a line that already held the text.
fn ax_value_insert_landed(before: Option<&str>, after: Option<&str>, text: &str) -> bool {
    let (Some(before), Some(after)) = (before, after) else {
        return false;
    };
    !before.is_empty() && after.matches(text).count() > before.matches(text).count()
}

/// kitty's text view in `window_id`: the addressed element, the window's
/// focused element, else the window's first `AXTextArea`, since kitty reports
/// no focused element while it is not active.
unsafe fn kitty_text_view(insert: &Insert) -> Option<Ax> {
    use crate::ax::bindings::{copy_children, window_of_app};

    let pid = insert.pid;
    if insert.element.is_some() || insert.window_id.is_none() {
        if let Some(element) = addressed_or_focused(pid, None, insert.element) {
            return Some(element);
        }
    }
    let window_id = insert.window_id.or_else(|| app_window_id(pid))?;
    let is_text_area =
        |element: &Ax| copy_string_attr(**element, "AXRole").as_deref() == Some("AXTextArea");
    focused_element_in_window(pid, window_id)
        .filter(is_text_area)
        .or_else(|| {
            let window = window_of_app(*Ax::app(pid)?, pid, window_id)?;
            copy_children(*window).into_iter().find(is_text_area)
        })
}

/// `pid`'s focused window, else its main window: an app that is not active
/// reports no focused element but still names these windows.
unsafe fn app_window_id(pid: i32) -> Option<u32> {
    use crate::ax::bindings::{ax_get_window_id, copy_element_attr};

    let app = Ax::app(pid)?;
    let window = copy_element_attr(*app, "AXFocusedWindow")
        .or_else(|| copy_element_attr(*app, "AXMainWindow"))?;
    ax_get_window_id(*window)
}

/// Whether a focused element takes typed text: a text role, or any element
/// that exposes a text selection (custom text views do).
///
/// # Safety
/// `element` must be a live `AXUIElementRef`.
unsafe fn focused_accepts_text(element: AXUIElementRef, role: &str) -> bool {
    is_text_input_role(role) || copy_range_attr(element, SELECTED_RANGE).is_some()
}

/// The text before a final Return, when `text` is one line plus that Return
/// and `role` is a single-line field. Such a field cannot hold a newline, so
/// the Return can only mean submit. An AX insert of the whole string cannot be
/// read back (the field drops the newline) and never submits, and typing the
/// string again after it doubled the text (Safari's address bar searched for
/// "netflix.com netflix.com"). So the line is inserted and confirmed alone,
/// and Return is sent as its own key.
fn single_line_submit_body<'a>(role: &str, text: &'a str) -> Option<&'a str> {
    if !matches!(role, "AXTextField" | "AXSearchField" | "AXComboBox") {
        return None;
    }
    let body = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix(['\n', '\r']))?;
    (!body.is_empty() && !body.contains(['\n', '\r', '\t'])).then_some(body)
}

/// The selection of a text element as a UTF-16 `(location, length)`.
///
/// # Safety
/// `element` must be a live `AXUIElementRef`.
unsafe fn selected_range(element: AXUIElementRef) -> Option<(usize, usize)> {
    let (location, length) = copy_range_attr(element, SELECTED_RANGE)?;
    Some((
        usize::try_from(location).ok()?,
        usize::try_from(length).ok()?,
    ))
}

/// Whether the read-back after an AX insert of a line proves the whole line
/// landed: it equals the expected value, and that value differs from the one
/// before the write (otherwise a no-op write reads the same).
fn submit_read_back_matches(
    pre_write: Option<&str>,
    expected: Option<&str>,
    after: Option<&str>,
) -> bool {
    match (pre_write, expected, after) {
        (Some(pre), Some(expected), Some(after)) => after == expected && expected != pre,
        _ => false,
    }
}

/// Whether an accepted AX write provably left the field as it was: both values
/// readable and equal. Only then is typing the line as keys safe.
fn write_left_field_untouched(pre_write: Option<&str>, after: Option<&str>) -> bool {
    matches!((pre_write, after), (Some(p), Some(a)) if p == a)
}

/// `value` with the UTF-16 range `location..location + length` replaced by
/// `body`, or `None` when the range is outside `value` or splits a character.
fn replace_utf16_range(value: &str, location: usize, length: usize, body: &str) -> Option<String> {
    let units: Vec<u16> = value.encode_utf16().collect();
    let end = location.checked_add(length)?;
    if end > units.len() {
        return None;
    }
    let head = String::from_utf16(&units[..location]).ok()?;
    let tail = String::from_utf16(&units[end..]).ok()?;
    Some(format!("{head}{body}{tail}"))
}

/// Whether an `AXSelectedText` write is safe for an app built on `toolkit`.
/// LibreOffice's VCL aborts in `ImpEditEngine::ImpInsertText` on such a write
/// (#7552), so it takes typed keys instead.
fn ax_selected_text_insert_is_safe(
    toolkit: Option<crate::input::pointer_toolkit::PointerReadingToolkit>,
) -> bool {
    toolkit != Some(crate::input::pointer_toolkit::PointerReadingToolkit::Vcl)
}

pub(super) fn is_text_input_role(role: &str) -> bool {
    matches!(
        role,
        "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField"
    )
}

/// Roles of a focused element that is an editing surface without being a text
/// field: a spreadsheet grid or cell, a document canvas, the scroll view that
/// hosts one (LibreOffice Calc and Writer, Numbers, Pages). Keys typed into
/// them edit the document, so a pid-routed key post is the right route.
/// Lists and outlines stay out: there typed keys move the selection.
fn is_editor_surface_role(role: &str) -> bool {
    matches!(
        role,
        "AXLayoutArea" | "AXLayoutItem" | "AXScrollArea" | "AXTable" | "AXCell" | "AXGroup"
    )
}

/// Custom editors can expose just the window and its traffic lights (#8690).
fn canvas_accepts_keys(
    confirmed: bool,
    bundle: &str,
    mut subroles: impl Iterator<Item = Option<String>>,
) -> bool {
    unfocused_window_accepts_keys(confirmed, bundle)
        && subroles.all(|subrole| {
            matches!(
                subrole.as_deref(),
                Some("AXCloseButton" | "AXMinimizeButton" | "AXZoomButton" | "AXFullScreenButton")
            )
        })
}

/// # Safety
/// `window` must be a live AX window.
unsafe fn canvas_window_accepts_keys(
    confirmed: bool,
    bundle: &str,
    window: AXUIElementRef,
) -> bool {
    let Ok(children) = crate::ax::bindings::copy_children_checked(window) else {
        return false;
    };
    canvas_accepts_keys(
        confirmed,
        bundle,
        children
            .iter()
            .map(|child| copy_string_attr(**child, "AXSubrole")),
    )
}

/// A window with no focused element takes keys only when it is the confirmed
/// key window and the app is not an item browser.
fn unfocused_window_accepts_keys(key_window_confirmed: bool, bundle_id: &str) -> bool {
    key_window_confirmed && !is_item_browser_app(bundle_id)
}

fn bundle_id_of(pid: i32) -> String {
    crate::apps::bundle_id_for_pid(pid).unwrap_or_default()
}

fn is_item_browser_app(bundle_id: &str) -> bool {
    matches!(bundle_id, "com.apple.finder" | "com.apple.dock")
}

fn editor_surface_accepts_keys(role: &str, bundle_id: &str) -> bool {
    is_editor_surface_role(role) && !is_item_browser_app(bundle_id)
}

/// Whether the keys for a panel service may type: its focused field takes
/// text, or it reports no focus to judge by. Only a focus that is known not to
/// take text (a file list, where keys would select by name) refuses.
fn panel_focus_may_take_text(recipient: i32) -> bool {
    crate::ax::bindings::focused_element_of_pid(recipient).is_none_or(|element| unsafe {
        let role = copy_string_attr(*element, "AXRole").unwrap_or_default();
        focused_accepts_text(*element, &role)
    })
}

const NO_FOCUSED_TEXT_INPUT: &str = "no_focused_text_input";

fn no_focused_text_input_refusal(
    something_focused: bool,
) -> cua_driver_core::background_input::BackgroundRefusal {
    let what = if something_focused {
        "the focused element in this window is not a text input"
    } else {
        "no element in this window has keyboard focus"
    };
    cua_driver_core::background_input::BackgroundRefusal {
        code: NO_FOCUSED_TEXT_INPUT,
        reason: format!(
            "{what}, so typed keys would act on the window instead (in Finder they move the \
             selection by type-to-select). Nothing was sent. Pass the field's element_token, or \
             x,y to focus it by pixel first. To rename a file in Finder, use set_value on its \
             name cell."
        ),
        advice: Some("px"),
    }
}

#[cfg(test)]
mod tests {
    /// Runs [`super::kitty_delivery`] on a view that reads `before` (blank, as
    /// an unfocused kitty reads) until written to, then "❯ git status", and
    /// whose writes return `err`. Also returns how often the view was read.
    fn kitty(
        err: crate::ax::bindings::AXError,
        before: &str,
    ) -> (Option<super::TypeTextOutcome>, usize) {
        let (written, reads) = (std::cell::Cell::new(false), std::cell::Cell::new(0));
        let value = || {
            reads.set(reads.get() + 1);
            Some(
                if written.get() {
                    "❯ git status"
                } else {
                    before
                }
                .to_string(),
            )
        };
        let write = || {
            written.set(true);
            err
        };
        let outcome = super::kitty_delivery(&AxWait::arm(0, &[]), value, write, "git status");
        (outcome, reads.get())
    }

    #[test]
    fn only_a_confirmed_activation_shortens_the_front_hold() {
        use std::time::Duration;
        assert_eq!(super::front_hold(true, true), Duration::ZERO);
        let activated = super::front_hold(false, true);
        assert!(!activated.is_zero());
        for already_front in [true, false] {
            assert!(super::front_hold(already_front, false) > activated);
        }
    }

    /// A completed write is verified once kitty's readable line gains the
    /// text. A line that only became readable proves nothing, and after an
    /// indeterminate error no read-back counts: kitty gaining focus can expose
    /// a line that already held the text.
    #[test]
    fn only_a_completed_kitty_write_is_verified_from_its_read_back() {
        use crate::ax::bindings::{kAXErrorFailure, kAXErrorSuccess};
        const CANNOT_COMPLETE: crate::ax::bindings::AXError = -25204;
        let outcome = kitty(kAXErrorSuccess, "❯ ").0.expect("a completed write");
        assert!(outcome.verified);
        assert_eq!(outcome.delivered_chars, Some(10));
        for (err, before) in [
            (kAXErrorSuccess, ""),
            (CANNOT_COMPLETE, "❯ "),
            (kAXErrorFailure, "❯ "),
        ] {
            let (outcome, reads) = kitty(err, before);
            let outcome = outcome.unwrap_or_else(|| panic!("error {err} fell back to keys"));
            assert!(!outcome.verified, "error {err}");
            assert_eq!(outcome.delivered_chars, None, "error {err}");
            assert_eq!(reads, 1, "error {err} on {before:?} awaits no read-back");
        }
    }

    /// Keys follow the AXValue write only when AX refused it outright: after
    /// an indeterminate error, or a write kitty took while unfocused, keys
    /// could type the text a second time.
    #[test]
    fn kitty_text_falls_back_to_keys_only_after_a_refused_ax_write() {
        use crate::ax::bindings::{
            kAXErrorAPIDisabled, kAXErrorAttributeUnsupported, kAXErrorFailure,
            kAXErrorIllegalArgument, kAXErrorInvalidUIElement, kAXErrorSuccess,
        };
        const CANNOT_COMPLETE: crate::ax::bindings::AXError = -25204;
        for err in [kAXErrorSuccess, CANNOT_COMPLETE, kAXErrorFailure] {
            assert!(kitty(err, "").0.is_some(), "error {err} fell back to keys");
        }
        for err in [
            kAXErrorAttributeUnsupported,
            kAXErrorIllegalArgument,
            kAXErrorInvalidUIElement,
            kAXErrorAPIDisabled,
        ] {
            assert!(kitty(err, "").0.is_none(), "error {err}");
        }
    }

    #[test]
    fn a_kitty_insert_lands_only_when_its_line_changed_to_hold_the_text() {
        use super::ax_value_insert_landed;
        assert!(ax_value_insert_landed(
            Some("❯ "),
            Some("❯ git status"),
            "git status"
        ));
        assert!(!ax_value_insert_landed(Some(""), Some(""), "git status"));
        assert!(!ax_value_insert_landed(
            Some("❯ git status"),
            Some("❯ git status"),
            "git status"
        ));
        assert!(!ax_value_insert_landed(None, None, "git status"));
        assert!(!ax_value_insert_landed(
            Some(""),
            Some("❯ git status"),
            "git status"
        ));
        assert!(!ax_value_insert_landed(
            Some("❯ git status\n❯ "),
            Some("❯ git status\n❯ ls"),
            "git status"
        ));
        assert!(ax_value_insert_landed(
            Some("❯ git status\n❯ "),
            Some("❯ git status\n❯ git status"),
            "git status"
        ));
    }

    #[test]
    fn libreoffice_never_takes_an_ax_selected_text_insert() {
        use super::ax_selected_text_insert_is_safe as safe;
        use crate::input::pointer_toolkit::PointerReadingToolkit;
        assert!(!safe(Some(PointerReadingToolkit::Vcl)));
        assert!(safe(None));
        assert!(safe(Some(PointerReadingToolkit::Tk)));
        assert!(safe(Some(PointerReadingToolkit::GdkQuartz)));
    }

    #[test]
    fn canvas_window_exposes_only_window_controls() {
        let chrome =
            ["AXCloseButton", "AXMinimizeButton", "AXZoomButton"].map(|role| Some(role.to_owned()));
        let accepts = |confirmed, bundle: &str| {
            canvas_accepts_keys(confirmed, bundle, chrome.clone().into_iter())
        };
        assert!(accepts(true, "example.editor"));
        assert!(!accepts(false, "example.editor"));
        assert!(!accepts(true, "com.apple.finder"));
        assert!(!accepts(true, "com.apple.dock"));
        assert!(canvas_accepts_keys(
            true,
            "example.editor",
            std::iter::empty()
        ));
        for content in [None, Some("AXStandardButton"), Some("AXOutlineRow")] {
            assert!(!canvas_accepts_keys(
                true,
                "example.editor",
                chrome
                    .clone()
                    .into_iter()
                    .chain([content.map(str::to_owned)])
            ));
        }
    }

    #[test]
    fn unfocused_window_needs_a_confirmed_key_window() {
        assert!(super::unfocused_window_accepts_keys(
            true,
            "org.libreoffice.script"
        ));
        assert!(!super::unfocused_window_accepts_keys(
            false,
            "org.libreoffice.script"
        ));
        assert!(!super::unfocused_window_accepts_keys(
            true,
            "com.apple.finder"
        ));
    }

    #[test]
    fn editor_surfaces_take_keys_but_item_browsers_do_not() {
        for role in ["AXLayoutArea", "AXScrollArea", "AXTable", "AXCell"] {
            assert!(super::editor_surface_accepts_keys(
                role,
                "org.libreoffice.script"
            ));
            assert!(super::editor_surface_accepts_keys(
                role,
                "com.apple.iWork.Numbers"
            ));
            assert!(!super::editor_surface_accepts_keys(
                role,
                "com.apple.finder"
            ));
        }
        for role in ["AXOutline", "AXList", "AXRow", "AXButton", "AXMenuItem", ""] {
            assert!(!super::editor_surface_accepts_keys(
                role,
                "org.libreoffice.script"
            ));
        }
    }

    #[test]
    fn chromium_native_field_refuses_only_background_submits() {
        let refusal = super::chromium_native_field_submit_refusal(true, "file:///tmp/report.log\n")
            .expect("a submit into the address bar is refused");
        assert_eq!(refusal.code, "browser_field_needs_keystrokes");
        assert_eq!(refusal.advice, Some("foreground"));
        assert!(refusal.reason.contains("delivery_mode:\"foreground\""));
        assert!(super::chromium_native_field_submit_refusal(true, "a\rb").is_some());
        // Plain text still inserts (with a note); other surfaces are untouched.
        assert!(super::chromium_native_field_submit_refusal(true, "example.com").is_none());
        assert!(super::chromium_native_field_submit_refusal(false, "example.com\n").is_none());
    }

    #[test]
    fn only_a_non_frontmost_chromium_browser_forces_per_character_unicode() {
        for id in [
            "com.google.Chrome",
            "com.google.Chrome.canary",
            "org.chromium.Chromium",
            "com.brave.Browser",
            "com.microsoft.edgemac",
            "com.vivaldi.Vivaldi",
            "com.operasoftware.Opera",
            "org.alex313031.thorium",
        ] {
            assert!(
                super::needs_single_characters(id, false, || false),
                "background {id}"
            );
            assert!(
                !super::needs_single_characters(id, false, || true),
                "frontmost {id}"
            );
        }
        assert!(!super::needs_single_characters(
            "com.google.Chrome",
            true,
            || false
        ));
        for id in [
            "com.github.Electron",
            "com.microsoft.VSCode",
            "com.tinyspeck.slackmacgap",
            "com.apple.Safari",
            "com.apple.TextEdit",
            "org.mozilla.firefox",
            "",
        ] {
            assert!(
                !super::needs_single_characters(id, false, || panic!("the front was read")),
                "{id}"
            );
        }
    }

    #[test]
    fn browser_identities_take_the_activating_rung() {
        for id in [
            "com.google.Chrome",
            "com.google.Chrome.canary",
            "org.chromium.Chromium",
            "com.brave.Browser",
            "com.microsoft.edgemac",
            "com.vivaldi.Vivaldi",
        ] {
            assert!(super::is_chromium_identity(id), "{id}");
        }
        for id in [
            "org.libreoffice.script",
            "com.apple.TextEdit",
            "com.tinyspeck.slackmacgap",
            "",
        ] {
            assert!(!super::is_chromium_identity(id), "{id}");
        }
    }

    use super::*;

    fn insert(text: &str, window_id: Option<u32>, terminal: bool) -> Insert<'_> {
        Insert {
            pid: -1,
            text,
            chars: text.chars().count(),
            delay_ms: 0,
            element: None,
            element_index: None,
            window_id,
            terminal,
        }
    }

    fn background_route(keyboard_policy: BackgroundKeyboardPolicy) -> KeyboardRoute {
        KeyboardRoute {
            delivery_mode: super::super::DeliveryMode::BackgroundPreferred,
            keyboard_policy,
            explicit_target: false,
            prompt: PromptInput::Refuse,
            under_lock: false,
        }
    }

    /// A semantic-only policy must refuse the terminal short-circuit before
    /// any CGEvent is posted: terminals have no semantic AX rung, so nothing
    /// safe remains and the carried refusal comes back unchanged.
    #[test]
    fn semantic_only_policy_refuses_terminal_cgevent_rung() {
        let refusal = BackgroundRefusal {
            code: cua_driver_core::background_input::refusal_codes::SAME_PID_KEYBOARD_AMBIGUITY,
            reason: "test".into(),
            advice: None,
        };
        let r = type_text_blocking(
            &insert("x", Some(7), true),
            background_route(BackgroundKeyboardPolicy::SemanticOnly(refusal.clone())),
        );
        match r {
            Ok(TypeTextDelivery::Refused(returned)) => assert_eq!(returned, refusal),
            other => panic!("expected a structured refusal, got {:?}", other.is_ok()),
        }
    }

    /// Untargeted background text with nothing text-like focused in the
    /// window is refused before any key event (Finder type-to-select).
    #[test]
    fn untargeted_text_without_a_focused_text_input_is_refused() {
        let result = type_in_background(
            &insert("renamed.txt", Some(7), false),
            BackgroundKeyboardPolicy::Allowed,
            false,
            false,
        )
        .expect("the refusal is a delivery outcome");
        match result {
            TypeTextDelivery::Refused(refusal) => {
                assert_eq!(refusal.code, NO_FOCUSED_TEXT_INPUT);
                assert!(refusal.reason.contains("Nothing was sent"));
                assert_eq!(refusal.advice, Some("px"));
            }
            _ => panic!("expected the no_focused_text_input refusal"),
        }
    }

    #[test]
    fn text_roles_take_typed_text() {
        for role in ["AXTextField", "AXTextArea", "AXComboBox", "AXSearchField"] {
            assert!(is_text_input_role(role), "{role}");
        }
        for role in ["AXOutline", "AXList", "AXRow", "AXWindow", "AXGroup", ""] {
            assert!(!is_text_input_role(role), "{role}");
        }
        assert!(no_focused_text_input_refusal(true)
            .reason
            .starts_with("the focused element in this window is not a text input"));
        assert!(no_focused_text_input_refusal(false)
            .reason
            .starts_with("no element in this window has keyboard focus"));
    }

    #[test]
    fn oversized_synthesis_is_refused_before_the_terminal_event_path() {
        let text = "x".repeat(6_500);
        let result = type_text_blocking(
            &insert(&text, None, true),
            background_route(BackgroundKeyboardPolicy::Allowed),
        )
        .expect("preflight refusal must not attempt the invalid pid");
        let TypeTextDelivery::SynthesisRefused {
            path,
            refusal,
            ax_attempt,
        } = result
        else {
            panic!("oversized terminal synthesis must fail before mutation");
        };
        assert_eq!(path, PATH_KEY_EVENTS);
        assert_eq!(ax_attempt, AxAttempt::NotAttempted);
        assert_eq!(refusal.requested_chars, 6_500);
        assert_eq!(refusal.estimated_duration_ms, 106_000);
        assert_eq!(refusal.max_chunk_chars, 6_125);
    }

    #[test]
    fn synthesis_preflight_accepts_the_exact_transport_safe_boundary() {
        assert!(synthesis_preflight(false, 6_125, 0).is_none());
        assert!(synthesis_preflight(false, 6_126, 0).is_some());
    }

    #[test]
    fn large_atomic_ax_payloads_are_not_subject_to_the_synthesis_budget() {
        assert_eq!(
            ax_insert_progress(None, Some(&"x".repeat(11_500)), &"x".repeat(11_500), true),
            TypedProgress::Complete,
            "a successful one-call AX insertion remains eligible regardless of size"
        );
    }

    #[test]
    fn refusal_diagnostics_distinguish_safe_chunking_from_indeterminate_ax() {
        let refusal =
            synthesis_preflight(false, 6_500, 0).expect("payload must exceed the synthesis budget");
        let safe = synthesis_refusal_result(PATH_KEY_EVENTS, &refusal, AxAttempt::Rejected);
        let safe = safe.structured_content.expect("structured refusal");
        assert_eq!(safe["code"], "type_text_synthesis_budget_exceeded");
        assert_eq!(safe["effect"], "refused");
        assert_eq!(safe["delivered_chars"], 0);
        assert_eq!(safe["synthesized_chars"], 0);
        assert_eq!(safe["retryable"], true);
        assert_eq!(safe["escalation"]["recommended"], "chunk");

        let indeterminate =
            synthesis_refusal_result(PATH_KEY_EVENTS, &refusal, AxAttempt::Unverifiable);
        let indeterminate = indeterminate
            .structured_content
            .expect("structured indeterminate result");
        assert_eq!(indeterminate["effect"], "indeterminate");
        assert!(indeterminate.get("delivered_chars").is_none());
        assert_eq!(indeterminate["synthesized_chars"], 0);
        assert_eq!(indeterminate["retryable"], false);
        assert_eq!(
            indeterminate["escalation"]["recommended"],
            "get_window_state"
        );
    }

    #[test]
    fn only_gecko_browsers_are_trusted_to_apply_a_write_late() {
        for gecko in [
            "org.mozilla.firefox",
            "org.mozilla.nightly",
            "app.zen-browser.zen",
        ] {
            assert!(applies_write_before_axvalue_updates(gecko), "{gecko}");
        }
        for other in [
            "com.google.Chrome",
            "com.apple.Safari",
            "com.github.Electron",
            "com.trycua.harness.tauri",
        ] {
            assert!(!applies_write_before_axvalue_updates(other), "{other}");
        }
    }

    #[test]
    fn an_accepted_web_write_is_never_typed_again_as_keys() {
        use TypedProgress::{Unchanged, Unverifiable};
        // Firefox took the write and showed it a moment later; typing it as
        // keys too left "plain-17plain-17" in the field (#5383).
        assert_eq!(
            unlanded_ax_write(Some(Unchanged), || true),
            UnlandedAxWrite::MayHaveLanded
        );
        assert_eq!(
            unlanded_ax_write(Some(Unchanged), || false),
            UnlandedAxWrite::TypeKeys(AxAttempt::Unchanged)
        );
        // An unreadable AXValue there is no evidence either: Zen doubled
        // "BONSAI_TOKEN abc123" the same way (#6269).
        assert_eq!(
            unlanded_ax_write(Some(Unverifiable), || true),
            UnlandedAxWrite::MayHaveLanded
        );
        assert_eq!(
            unlanded_ax_write(Some(Unverifiable), || false),
            UnlandedAxWrite::TypeKeys(AxAttempt::Unverifiable)
        );
        assert_eq!(
            unlanded_ax_write(None, || true),
            UnlandedAxWrite::TypeKeys(AxAttempt::Rejected)
        );
    }

    #[test]
    fn submit_needs_the_read_back_to_equal_the_full_insert() {
        use super::replace_utf16_range as expect;
        // Each case: value and selection before, line, what a full insert
        // leaves. Partial writes that happen to read as "complete" differ.
        assert_eq!(
            expect("", 0, 0, "netflix.com").as_deref(),
            Some("netflix.com")
        );
        let url = "https://a.test/";
        assert_eq!(
            expect(url, 0, 15, "netflix.com").as_deref(),
            Some("netflix.com")
        );
        // Already held the line, caret at end: a no-op write reads "netflix.com".
        assert_ne!(
            expect("netflix.com", 11, 0, "netflix.com").as_deref(),
            Some("netflix.com")
        );
        // "fo" + partial "o" reads "foo"; a full insert reads "fofoo".
        assert_eq!(expect("fo", 2, 0, "foo").as_deref(), Some("fofoo"));
        // "foo" + partial "f" reads "foof"; a full insert reads "foofoo".
        assert_eq!(expect("foo", 3, 0, "foo").as_deref(), Some("foofoo"));
        assert_eq!(expect("ab", 1, 0, "X").as_deref(), Some("aXb"));
        // UTF-16 ranges: an emoji is two units.
        assert_eq!(expect("😀b", 2, 1, "c").as_deref(), Some("😀c"));
        assert_eq!(expect("😀", 1, 0, "c"), None);
        assert_eq!(expect("ab", 1, 5, "c"), None);
    }

    #[test]
    fn only_an_untouched_field_falls_back_to_keys_after_a_submit_write() {
        use super::write_left_field_untouched as untouched;
        assert!(untouched(Some("abc"), Some("abc")));
        // Changed into something other than the full insert.
        assert!(!untouched(Some("abcdef"), Some("f")));
        // Unreadable before or after: a partial write cannot be ruled out.
        assert!(!untouched(None, Some("abc")));
        assert!(!untouched(Some("abc"), None));
        assert!(!untouched(None, None));
    }

    #[test]
    fn submit_read_back_must_differ_from_the_pre_write_value() {
        use super::submit_read_back_matches as ok;
        assert!(ok(Some(""), Some("netflix.com"), Some("netflix.com")));
        // Selection already was the line: a no-op write reads the same.
        assert!(!ok(Some("foo"), Some("foo"), Some("foo")));
        // Partial write of "foo" over "fo".
        assert!(!ok(Some("fo"), Some("fofoo"), Some("foo")));
        assert!(!ok(None, Some("x"), Some("x")));
        assert!(!ok(Some(""), None, Some("x")));
        assert!(!ok(Some(""), Some("x"), None));
    }

    #[test]
    fn single_line_fields_split_off_one_trailing_return() {
        for (role, text, expected) in [
            ("AXTextField", "netflix.com\n", Some("netflix.com")),
            ("AXSearchField", "query\r", Some("query")),
            ("AXComboBox", "A1\r\n", Some("A1")),
            ("AXTextField", "netflix.com", None),
            ("AXTextField", "\n", None),
            ("AXTextField", "a\n\n", None),
            ("AXTextField", "a\nb\n", None),
            ("AXTextField", "a\tb\n", None),
            ("AXTextArea", "line\n", None),
        ] {
            assert_eq!(
                super::single_line_submit_body(role, text),
                expected,
                "role={role} text={text:?}"
            );
        }
    }

    #[test]
    fn an_ax_write_that_changed_the_field_is_not_typed_again() {
        assert_eq!(
            unlanded_ax_write(Some(TypedProgress::Changed), || panic!("not asked")),
            UnlandedAxWrite::Changed
        );
        assert_eq!(
            unlanded_ax_write(Some(TypedProgress::Partial(2)), || panic!("not asked")),
            UnlandedAxWrite::Partial(2)
        );
    }

    #[test]
    fn a_locked_send_to_a_terminal_names_the_terminal_emulator() {
        let terminal = insert("x", None, true).keys_outcome((false, None));
        assert_eq!(
            terminal.detail,
            " via CGEvent (terminal emulator, 0ms delay)"
        );
        assert_eq!(terminal.path, PATH_KEY_EVENTS);
        assert!(!terminal.verified);
        assert_eq!(terminal.delivered_chars, None);
        let slow = Insert {
            delay_ms: 30,
            ..insert("x", None, false)
        };
        assert_eq!(
            slow.keys_outcome((false, None)).detail,
            " via CGEvent (30ms delay)"
        );
    }

    #[test]
    fn default_delay_selects_batched_typing() {
        assert_eq!(DEFAULT_DELAY_MS, 0);
    }

    #[test]
    fn delivery_unchanged_web_is_unverifiable() {
        for web in [true, false] {
            assert_eq!(
                await_typed_delivery(
                    Some(""),
                    "hello",
                    false,
                    std::time::Instant::now(),
                    || Some(String::new()),
                    || web,
                ),
                (false, if web { None } else { Some(0) }),
            );
        }
    }

    #[test]
    fn delivery_web_keeps_polling_and_preserves_positive_progress() {
        for complete in [true, false] {
            let mut reads = 0;
            let result = await_typed_delivery(
                Some(""),
                "hello",
                false,
                std::time::Instant::now() + std::time::Duration::from_millis(30),
                || {
                    reads += 1;
                    Some(
                        if reads == 1 {
                            ""
                        } else if complete {
                            "hello"
                        } else {
                            "he"
                        }
                        .to_owned(),
                    )
                },
                || panic!("positive progress must not probe ancestry"),
            );
            assert!(reads >= 2);
            assert_eq!(
                result,
                if complete {
                    (true, Some(5))
                } else {
                    (false, Some(2))
                }
            );
        }
    }

    #[test]
    fn delivery_unreadable_does_not_probe_ancestry() {
        assert_eq!(
            await_typed_delivery(
                Some(""),
                "hello",
                false,
                std::time::Instant::now(),
                || None,
                || panic!("unreadable values must not probe ancestry"),
            ),
            (false, None),
        );
    }

    #[test]
    fn incomplete_web_ancestry_does_not_distrust_a_read_back() {
        assert!(!web_readback_is_untrusted(
            WebAreaClassification::Incomplete
        ));
        assert!(web_readback_is_untrusted(
            WebAreaClassification::WindowFocusUnavailable
        ));
    }

    #[test]
    fn a_web_echo_never_recommends_the_completed_pixel_rung() {
        let next = |electron, pixel_focused| {
            let echo = Unconfirmed::WebEcho {
                electron,
                pixel_focused,
            };
            echo.escalation().map(|(recommended, _)| recommended)
        };
        assert_eq!(next(true, false), Some("px"));
        assert_eq!(next(true, true), None);
        assert_eq!(next(false, false), Some("page"));
        assert_eq!(next(false, true), Some("page"));
    }

    #[test]
    fn an_unconfirmed_terminal_insert_is_never_sent_to_the_foreground() {
        assert_eq!(Unconfirmed::Terminal.escalation(), None);
        let note = Unconfirmed::Terminal.note();
        assert!(note.contains("password prompt"), "{note}");
        assert!(note.contains("do not type the text again"), "{note}");
        assert!(!note.contains("delivery_mode"), "{note}");

        let (recommended, _) = Unconfirmed::Background.escalation().expect("a next route");
        assert_eq!(recommended, "foreground");
        let note = Unconfirmed::Background.note();
        assert!(note.contains("re-call with delivery_mode:\"foreground\""));
        assert_eq!(Unconfirmed::Foreground.escalation(), None);
    }

    #[test]
    fn foreground_typing_skips_long_rearm_when_target_is_already_frontmost() {
        assert_eq!(foreground_settle_ms(42, Some(42)), 20);
        assert_eq!(foreground_settle_ms(42, Some(7)), 200);
        assert_eq!(foreground_settle_ms(42, None), 200);
    }

    #[test]
    fn key_forwarder_text_fails_closed_without_foreground_window() {
        for (forwarder, code) in [
            (
                KeyForwarder::ScreenSharing,
                "SCREEN_SHARING_REQUIRES_FOREGROUND_HID",
            ),
            (
                KeyForwarder::IosSimulator,
                "IOS_SIMULATOR_REQUIRES_FOREGROUND_HID",
            ),
        ] {
            for (foreground, window_id) in [(false, None), (false, Some(7)), (true, None)] {
                let result = key_forwarder_delivery_error(Some(forwarder), foreground, window_id)
                    .expect("unsafe key-forwarder route must be refused");
                assert_eq!(result.is_error, Some(true));
                let structured = result.structured_content.unwrap();
                assert_eq!(structured["code"], code);
                assert_eq!(structured["effect"], "refused");
                assert_eq!(structured["escalation"]["recommended"], "foreground");
                assert_eq!(structured["escalation"]["requires"][0], "window_id");
            }
            assert!(key_forwarder_delivery_error(Some(forwarder), true, Some(7)).is_none());
        }
        assert!(key_forwarder_delivery_error(None, false, None).is_none());
    }

    #[test]
    fn foreground_hid_type_text_maps_dead_and_mismatched_windows_to_structured_refusals() {
        let pid = std::process::id() as libc::pid_t;
        let start = std::time::Instant::now();
        let err = crate::input::skylight::with_foreground_hid_activation_prepared(
            pid,
            0,
            || panic!("must not prepare typing on a closed window"),
            || panic!("must not dispatch typing to a closed window"),
        )
        .unwrap_err();
        assert!(
            start.elapsed() < std::time::Duration::from_millis(200),
            "dead window must fail fast without waiting for focus settle"
        );
        let failure = delivery_failed(pid, Some(0), true, err);
        assert_eq!(failure.is_error, Some(true));
        let structured = failure.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], "window_not_found");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
        assert_eq!(structured["pid"], pid);
        assert_eq!(structured["window_id"], 0);
        assert_eq!(
            structured["message"],
            "window_id 0 is closed, stale, or unknown"
        );

        let mismatch = delivery_failed(
            42,
            Some(122),
            true,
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
        assert_eq!(mismatch.is_error, Some(true));
        let mismatch_structured = mismatch.structured_content.expect("structured refusal");
        assert_eq!(mismatch_structured["code"], "window_pid_mismatch");
        assert_eq!(mismatch_structured["effect"], "refused");
        assert_eq!(mismatch_structured["dispatched"], false);
        assert_eq!(mismatch_structured["pid"], 42);
        assert_eq!(mismatch_structured["window_id"], 122);
        assert_eq!(mismatch_structured["owner_pid"], 99);
        assert_eq!(mismatch_structured["owner_app_name"], "Browser");

        let other = delivery_failed(42, Some(7), true, anyhow::anyhow!("window never focused"));
        assert_eq!(other.is_error, Some(true));
        assert!(other.structured_content.is_none());
    }

    #[test]
    fn live_fact_source_for_action_and_pre_type_snapshot_contract() {
        use cua_driver_core::background_input::BackgroundAction;

        let unlocked_exact = crate::tools::LiveFactSource::for_action(
            42,
            7,
            None,
            BackgroundAction::ExactWindowKeys,
            false,
        );
        assert!(!unlocked_exact.count_competing_keyboard);
        assert!(!unlocked_exact.count_locked_siblings);

        let locked_insert = crate::tools::LiveFactSource::for_action(
            42,
            7,
            None,
            BackgroundAction::InsertText,
            true,
        );
        assert!(locked_insert.count_competing_keyboard);
        assert!(locked_insert.count_locked_siblings);

        let mut cache = crate::windows::OnScreenWindows::default();
        let mut captures = 0usize;
        let _ = cache.get_or_capture_with(|| {
            captures += 1;
            vec![crate::windows::WindowDescription {
                window_id: 7,
                pid: 42,
                app_name: "App".into(),
                title: "Doc".into(),
                bounds: crate::windows::WindowBounds {
                    x: 0.0,
                    y: 0.0,
                    width: 400.0,
                    height: 300.0,
                },
                layer: 0,
                is_on_screen: true,
                alpha: 1.0,
            }]
        });
        assert_eq!(captures, 1);
        assert_eq!(cache.clone().as_deref().expect("reused").len(), 1);
        cache.clear();
        assert!(cache.as_deref().is_none());
    }
}

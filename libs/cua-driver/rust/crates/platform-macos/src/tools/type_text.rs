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

use async_trait::async_trait;
use cua_driver_contract::TypeTextInput;
use cua_driver_core::desktop_state::spawn_blocking;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_typed_projection,
};
use serde_json::Value;
use std::sync::Arc;

use crate::apps;
use crate::ax::bindings::{
    copy_string_attr, focused_element_of_pid, kAXErrorSuccess, set_string_attr, AXUIElementRef,
};
use crate::focus_guard;
use crate::input::keyboard::KeyForwarder;
use crate::window_change_detector::WindowChangeDetector;
use core_foundation::base::CFRelease;
use cua_driver_core::background_input::BackgroundRefusal;
use cua_driver_core::security_prompt::PromptInput;

use super::ToolState;

pub struct TypeTextTool {
    pub state: Arc<ToolState>,
}

impl TypeTextTool {
    pub fn new(state: Arc<ToolState>) -> Self {
        Self { state }
    }
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "type_text".into(),
        description: "Insert at the token or focused element with AXSelectedText. For special keys use press_key \
            or hotkey. If AX is unsupported or unsafe, use key events within the transport budget. \
            Longer inputs return a safe chunk size. target_focus_unconfirmed means no key was sent.\n\
            \n\
            AX echoes cannot confirm web input. Inspect the screenshot for an unverifiable result or \
            use get_browser_state and browser_cdp with Input.insertText. Some web views refuse background delivery. For \
            embedded web fields, x/y without a token clicks then types. Open closed controls with AX \
            first. Use foreground only if background delivery fails.".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "required": ["text"],
            "properties": {
                "session": cua_driver_core::tool_schema::session_schema(),
                "pid":  { "type": "integer", "description": "Target process ID." },
                "text": { "type": "string",  "description": "Text to insert." },
                "literal": { "type": "boolean", "description": "Type text exactly as given; by default a trailing run of unbalanced agent-protocol closing tags is dropped." },
                "window_id": {
                    "type": "integer",
                    "description": "Window ID. Omit with element_token."
                },
                "element_token": cua_driver_core::tool_schema::element_token_schema(),
                "x": { "type": "number", "description": "Screenshot-pixel X of the field (get_window_state PNG, as in click). With y and no element_token, pixel-clicks to focus, then types." },
                "y": { "type": "number", "description": "Screenshot-pixel Y (see x)." },
                "delay_ms": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 200,
                    "description": "Ms between characters in the CGEvent fallback. Default 0: characters go in batched key events, fast. Set a positive value for one paced key per character (debounced search boxes)."
                },
                "scope": { "type": "string", "enum": ["window", "desktop"], "default": "window", "description": "\"desktop\" with no pid/window_id types into the frontmost app." },
                "delivery_mode": {
                    "type": "string",
                    "enum": ["background", "foreground"],
                    "description": "Default \"background\": AX insert, then CGEvent keys, no focus steal. \"foreground\": front the window, type, restore; last resort for surfaces (WhatsApp/Catalyst) where background keys do not land."
                },
                "locked_input": super::locked_input_schema()
            },
            "additionalProperties": false
        }),
        read_only:   false,
        destructive: true,
        idempotent:  false,
        open_world:  true,
    })
}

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

#[async_trait]
impl Tool for TypeTextTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        if args.opt_str("scope").as_deref() == Some("desktop")
            && args.get("pid").is_none()
            && args.get("window_id").is_none()
        {
            let input = match parse_typed_projection::<TypeTextInput>("type_text", &args) {
                Ok(input) => input,
                Err(result) => return result,
            };
            let text = cua_driver_core::text_sanitize::strip_unless_literal(&input.text, &args)
                .into_owned();
            let delay_ms = args.u64_or("delay_ms", DEFAULT_DELAY_MS).min(200);
            if let Some(refusal) = synthesis_preflight(
                TextDeliveryRoute::UnicodeSynthesis,
                text.chars().count(),
                delay_ms,
            ) {
                return synthesis_refusal_result("hid", &refusal, AxAttempt::NotAttempted);
            }
            super::cursor_tools::position_desktop_keyboard_cursor(&self.state, &args).await;
            let prompt = PromptInput::from_args(&args);
            let result = spawn_blocking(move || {
                crate::input::keyboard::type_text_global(prompt, &text, delay_ms)
            })
            .await;
            return match result {
                Ok(Ok(())) => {
                    ToolResult::text("Typed text into the frontmost desktop application.")
                        .with_structured(serde_json::json!({
                            "scope": "desktop",
                            "path": "hid",
                            "effect": "unverifiable"
                        }))
                }
                Ok(Err(error)) => {
                    crate::security_prompt::tool_result(&error).unwrap_or_else(|| {
                        ToolResult::error(format!("desktop type_text failed: {error}"))
                    })
                }
                Err(error) => ToolResult::error(format!("desktop type_text task failed: {error}")),
            };
        }
        let pid = match super::target_pid(&self.state, &args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let text_raw = match args.require_str("text") {
            Ok(v) => v,
            Err(e) => return e,
        };
        // Strip trailing agent-protocol closing tags — see
        // cua_driver_core::text_sanitize docs for rationale.
        let text =
            cua_driver_core::text_sanitize::strip_unless_literal(&text_raw, &args).into_owned();
        let window_id_arg = args.opt_u64("window_id");
        let resolved = match self.state.snapshots.resolve(pid, &args) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let (element_index, window_id, element_guard) = resolved.into_parts(window_id_arg);
        let window_id = match super::native_window_id(window_id) {
            Ok(window_id) => window_id,
            Err(error) => return error,
        };
        let delay_ms = args.u64_or("delay_ms", DEFAULT_DELAY_MS);
        let delivery_mode = super::DeliveryMode::parse(args.opt_str("delivery_mode").as_deref());
        if let Some(error) = key_forwarder_delivery_error(
            crate::input::keyboard::key_forwarder_for_pid(pid),
            delivery_mode.is_foreground(),
            window_id,
        ) {
            return error;
        }

        // Argument-shape errors are reported before any gating or retained
        // lookups: a malformed call must fail the same way regardless of
        // background-target state.
        let px = args.get("x").and_then(|v| v.as_f64());
        let py = args.get("y").and_then(|v| v.as_f64());
        if px.is_some() && py.is_some() && element_index.is_some() {
            return ToolResult::error(
                "Pass either element_token (ax) or x,y (px) to type_text, not both.",
            );
        }

        let element_guard = element_guard.zip(element_index);

        // ── Exact-target background gate (macOS background input v1) ──
        // A window-addressed background insert must prove exact delivery
        // before any input — including the px focus click — is sent. The pure
        // core decides once from fresh facts: full keyboard ladder, semantic
        // AX write only (exact element, no CGEvent fallback), or a structured
        // refusal. delivery_mode:"foreground" stays the caller's explicit
        // last resort and is not gated here.
        let locked_input = args.get("locked_input").and_then(Value::as_bool) == Some(true);
        let (_mutation_lease, keyboard_policy, under_lock) = match window_id {
            Some(wid) if !delivery_mode.is_foreground() => {
                let gate_element_ptr = element_guard.as_ref().map(|(g, _)| g.as_ptr());
                match background_keyboard_policy(pid, wid, gate_element_ptr, locked_input).await {
                    Ok((lease, policy, under_lock)) => (Some(lease), policy, under_lock),
                    Err(refusal_result) => return refusal_result,
                }
            }
            _ => (None, BackgroundKeyboardPolicy::Allowed, false),
        };
        if let (Some((element, _)), Some(wid)) = (element_guard.as_ref(), window_id) {
            if let Some(refusal) = super::refuse_if_disabled(
                pid,
                wid,
                element,
                "type_text",
                delivery_mode.is_foreground(),
            )
            .await
            {
                return refusal;
            }
        }

        // ── px form: focus by pixel-click, then type into the focused element ──
        // Pass x,y (no element_token) for an *element px action*: pixel-click the
        // field to give the Chromium/Electron renderer the real keyboard focus the
        // AX path can't, then fall through to the focused-element type path (which
        // escalates AX → CGEvent and lands once focused). Reuses ClickTool's exact
        // coordinate translation + delivery_mode, so it lands on the same pixel a
        // px-click would.
        let used_pixel_focus = px.is_some() && py.is_some();
        if let (true, Some(wid), true) = (under_lock, window_id, used_pixel_focus) {
            return super::locked_pixel_refusal(pid, wid);
        }
        if let (Some(cx), Some(cy)) = (px, py) {
            // The px form has no exact element for a semantic-only write; when
            // the keyboard rung is refused, refuse before the focus click too.
            if let BackgroundKeyboardPolicy::SemanticOnly(ref refusal) = keyboard_policy {
                let wid = window_id.expect("gate ran only with window_id");
                return super::background_refusal_result(pid, wid, refusal);
            }
            let from_zoom = args
                .get("from_zoom")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if let Err(e) = super::focus_by_pixel(
                &self.state,
                pid,
                window_id,
                cx,
                cy,
                delivery_mode.is_foreground(),
                args.opt_str("session"),
                args.opt_str("_session_id"),
                from_zoom,
                false,
                _mutation_lease.as_ref(),
            )
            .await
            {
                return e;
            }
            // element_index stays None → the type path below writes to the now-
            // focused element via the CGEvent (key_events) rung.
        }
        let element_ptr = element_guard
            .as_ref()
            .map(|(g, idx)| (g.as_ptr(), Some(*idx)));

        let electron_background_ax_unsafe = element_ptr.is_some()
            && crate::browser::electron_js::ElectronJs::is_electron(pid)
            && electron_background_ax_ancestry_is_unsafe(classify_target_web_area(
                pid,
                element_ptr,
                window_id,
            ));
        if let Some(refusal) = electron_background_ax_refusal(
            delivery_mode,
            element_ptr.is_some(),
            used_pixel_focus,
            electron_background_ax_unsafe,
        ) {
            let wid = window_id.expect("AX element targets require window_id");
            return super::background_refusal_result(pid, wid, &refusal);
        }

        // A Chromium browser's own text fields (the address bar) take an AX
        // insert as display text only: Return, background or foreground, does
        // not submit it, and background keystrokes never reach the browser.
        let chromium_native_field = !delivery_mode.is_foreground()
            && !used_pixel_focus
            && is_chromium_identity(&apps::bundle_id_for_pid(pid).unwrap_or_default())
            && matches!(
                classify_target_web_area(pid, element_ptr, window_id),
                WebAreaClassification::NonWebContent
            );
        if let Some(refusal) = chromium_native_field_submit_refusal(chromium_native_field, &text) {
            return match window_id {
                Some(wid) => super::background_refusal_result(pid, wid, &refusal),
                None => ToolResult::error(refusal.reason.clone()),
            };
        }

        if let (Some((element, _)), Some(wid)) = (element_guard.as_ref(), window_id) {
            let center_guard = element.clone();
            if let Ok((Some((screen_x, screen_y)), target_rect)) = spawn_blocking(move || unsafe {
                let el = center_guard.as_ptr() as AXUIElementRef;
                (
                    crate::ax::bindings::element_screen_center(el),
                    crate::ax::bindings::element_screen_rect(el),
                )
            })
            .await
            {
                let cursor_key = super::cursor_tools::resolve_cursor_key(&args);
                crate::cursor::overlay::send_command(
                    cursor_key.clone(),
                    cursor_overlay::OverlayCommand::PinAbove(wid as u64),
                );
                crate::cursor::overlay::animate_cursor_to_target(
                    cursor_key.clone(),
                    screen_x,
                    screen_y,
                    target_rect,
                )
                .await;
                self.state
                    .cursor_registry
                    .update_position(&cursor_key, screen_x, screen_y);
            }
        }
        // Untargeted text still gives a named session visible feedback: its
        // remembered position, or the window centre on the first action.
        if element_guard.is_none() && !used_pixel_focus {
            super::cursor_tools::position_keyboard_cursor(&self.state, &args, window_id, None)
                .await;
        }
        let text_clone = text.clone();
        let char_count = text.chars().count();

        // ── Focus-suppression wrap (Swift WindowChangeDetector + FocusGuard) ──
        // Typing into a field can trigger autocomplete popovers or
        // Chrome/Safari's "Save Password?" prompt, both of which open
        // helper windows. Wrap so callers see them in the result suffix
        // and the wildcard suppressor catches reflex activations.
        let prior_front = apps::frontmost_pid();
        let snapshot = WindowChangeDetector::snapshot(prior_front);

        // Terminal-emulator short-circuit: when the target pid belongs
        // to a known terminal (Ghostty / Terminal.app / iTerm2 / …), the
        // AX value-set is silently dropped — see crate::terminal docs.
        // Skip the AX path entirely so the caller never sees the
        // "success but nothing typed" symptom.
        let is_terminal_target = crate::terminal::is_terminal_pid(pid);

        let blocking_policy = keyboard_policy.clone();
        let prompt = PromptInput::from_args(&args);
        let native_guard = element_guard.clone();
        let result = focus_guard::with_focus_suppressed(
            (!delivery_mode.is_foreground()).then_some(pid),
            prior_front,
            "type_text.AXSelectedText",
            || async move {
                spawn_blocking(move || {
                    let _native_guard = native_guard;
                    type_text_blocking(
                        pid,
                        &text_clone,
                        element_ptr,
                        delay_ms,
                        is_terminal_target,
                        KeyboardRoute {
                            delivery_mode,
                            window_id,
                            keyboard_policy: blocking_policy,
                            explicit_target: element_ptr.is_some() || used_pixel_focus,
                            key_window_confirmed: false,
                            prompt,
                            under_lock,
                        },
                    )
                })
                .await
            },
        )
        .await;

        let changes = super::finish_window_observation(snapshot).await;

        // Unwrap the delivery envelope: a structured refusal means no
        // actuator ran and the caller gets the exact reason.
        let result = match result {
            Ok(Ok(TypeTextDelivery::Refused(refusal))) => {
                let wid = window_id.expect("background refusals require a window target");
                return super::background_refusal_result(pid, wid, &refusal);
            }
            Ok(Ok(TypeTextDelivery::SynthesisRefused {
                path,
                refusal,
                ax_attempt,
            })) => return synthesis_refusal_result(path, &refusal, ax_attempt),
            Ok(Ok(TypeTextDelivery::Typed(outcome))) => Ok(Ok(outcome)),
            Ok(Err(error)) => Ok(Err(error)),
            Err(error) => Err(error),
        };

        match result {
            Ok(Ok(outcome)) if outcome.delivered_chars.is_some_and(|n| n < char_count) => {
                let delivered_chars = outcome.delivered_chars.unwrap_or_default();
                ToolResult::error(format!(
                    "type_text incomplete: delivered {delivered_chars} of {char_count} character(s){}; retry only the remaining suffix",
                    outcome.detail
                ))
                .with_structured(serde_json::json!({
                    "code": "type_text_incomplete",
                    "path": outcome.path,
                    "effect": "partial",
                    "requested_chars": char_count,
                    "delivered_chars": delivered_chars,
                    "retryable": true,
                    "retry_from_character": delivered_chars,
                }))
            }
            Ok(Ok(outcome)) => {
                let TypeTextOutcome {
                    detail,
                    path,
                    verified,
                    delivered_chars,
                } = outcome;
                // SURFACE-AWARE VERIFICATION. On any web-content surface —
                // Chromium/WebKit/Electron — AXValue is not independent renderer
                // evidence. It can report a changed value after either an AX write
                // or synthesized keystrokes while the renderer/DOM still observes
                // no edit (the Slack-search AND Chrome-on-X false-confirms). Detect
                // this at the ELEMENT level (an `AXWebArea` ancestor) so it covers
                // every browser + Electron uniformly, yet a browser's OWN native
                // chrome (address bar, toolbar) stays trusted. Probe ONLY when a
                // path with AXValue-only verification would otherwise confirm, so
                // native types and already-unverified deliveries pay nothing.
                let target_is_web_content = verified
                    && path_has_untrusted_web_readback(path)
                    && target_in_web_area(pid, element_ptr, window_id);
                let verification = surface_verification(path, verified, target_is_web_content);
                let verified = verification.verified;
                let untrusted_web_readback = verification.untrusted_web_readback;
                let web_rung = advises_web_rung(untrusted_web_readback, is_terminal_target);
                let electron_web_content =
                    web_rung && crate::browser::electron_js::ElectronJs::is_electron(pid);
                let (unconfirmed_note, foreground_next) =
                    unconfirmed_advice(path, is_terminal_target);

                // `verified:false` means the driver could not confirm the text
                // landed (Electron AX echo, unreadable AXValue on Catalyst, or a
                // CGEvent rung the app may have dropped). Don't dress that as a
                // confirmed insert — tell the agent to look, and point at the
                // right next rung.
                let (mark, note) = if verified {
                    ("✅ Inserted", String::new())
                } else if web_rung {
                    let next_step = if electron_web_content && used_pixel_focus {
                        "The pixel-focus rung already ran, so do not repeat it; verify the \
                         result via the screenshot."
                    } else {
                        "Nothing confirmed that the text landed: check the screenshot before \
                         relying on it. For a browser tab use `browser_cdp` with Input.insertText, `set_value` on the field, or `press_key`; for an embedded web \
                         view, re-type with the px form (x,y)."
                    };
                    (
                        "📨 Sent (unverified)",
                        format!(
                            " — web-content surface (Chromium / WebKit / Electron): \
                             AXValue read-back is not independent proof that the \
                             renderer/DOM observed the input. {next_step}"
                        ),
                    )
                } else {
                    ("📨 Sent (unverified)", unconfirmed_note.to_owned())
                };
                let note = if under_lock {
                    super::UNDER_LOCK_NOTE.to_owned()
                } else if chromium_native_field && path == PATH_AX {
                    format!("{note}{CHROMIUM_NATIVE_FIELD_NOTE}")
                } else {
                    note
                };
                let commit_unproven =
                    uncommitted_binding_target(element_ptr, target_is_web_content);
                let commit_note = if commit_unproven {
                    " The app takes this field's value at end-of-edit, which type_text does not deliver: press Tab or Return, or use set_value."
                } else {
                    ""
                };
                ToolResult::text(format!(
                    "{mark} {char_count} char(s){detail}.{note}{commit_note}{}",
                    changes.result_suffix()
                ))
                .with_structured({
                    // `effect` mirrors `verified`'s read-back tri-state: a TRUSTED
                    // positive read-back is "confirmed"; an unreadable/unchanged
                    // AXValue, a dropped CGEvent rung, or an Electron AX echo we
                    // refuse to trust is "unverifiable".
                    let mut s = serde_json::json!({
                        "path": path,
                        "characters": char_count,
                        "requested_chars": char_count,
                        "verified": verified,
                        "effect": if verified { "confirmed" } else { "unverifiable" },
                    });
                    if commit_unproven {
                        s["committed"] = serde_json::json!(
                            cua_driver_contract::ActionCommit::Unproven.as_wire()
                        );
                    }
                    if let Some(delivered_chars) = delivered_chars {
                        s["delivered_chars"] = serde_json::json!(delivered_chars);
                    }
                    if web_rung {
                        // Web-content AXValue read-back. A real browser TAB → the
                        // `page` tool (drives the DOM via CDP) is the reliable rung;
                        // an embedded web view (Electron, no CDP) → the element px
                        // action. It's a renderer/DOM-focus problem, never a
                        // foreground one.
                        let escalation =
                            match web_readback_next_rung(electron_web_content, used_pixel_focus) {
                                Some("px") => Some((
                                    "px",
                                    "Electron web view — AXValue read-back cannot prove \
                                 that the renderer observed the input. Confirm via the \
                                 screenshot; if it didn't land, re-type with the \
                                 element px action (x,y to pixel-focus the field, then \
                                 type).",
                                )),
                                Some("page") => Some((
                                    "page",
                                    "Browser web content: nothing confirmed that the DOM \
                                 observed the input (AXValue read-back cannot prove it, and AX \
                                 type_text on a contenteditable is racy). Check the screenshot. To \
                                 be sure, drive the tab's DOM with get_browser_state then \
                                 browser_cdp with Input.dispatchKeyEvent, or write a plain input with \
                                 set_value, or send keys with press_key.",
                                )),
                                _ => None,
                            };
                        if let Some((recommended, reason)) = escalation {
                            s["escalation"] = serde_json::json!({
                                "recommended": recommended,
                                "reason": reason,
                            });
                        }
                    } else if !verified && foreground_next && !under_lock {
                        s["escalation"] = serde_json::json!({
                            "recommended": "foreground",
                            "reason": "background insert could not be confirmed — \
                                       re-call with delivery_mode:\"foreground\" if a \
                                       screenshot shows the text didn't land."
                        });
                    }
                    if under_lock {
                        s["locked_input"] = true.into();
                    }
                    s
                })
            }
            Ok(Err(e)) => crate::security_prompt::tool_result(&e)
                .or_else(|| super::key_focus_unconfirmed_error(&e))
                .or_else(|| {
                    window_id.and_then(|wid| {
                        super::element_disabled_error(pid, wid, &e, delivery_mode.is_foreground())
                    })
                })
                .unwrap_or_else(|| ToolResult::error(format!("type_text failed: {e}"))),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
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
enum TextDeliveryRoute {
    AtomicAx,
    UnicodeSynthesis,
    PhysicalSynthesis,
}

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

/// What follows an AX write that did not read back as landed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnlandedAxWrite {
    /// Nothing landed or the write was refused: type the text as keys.
    TypeKeys(AxAttempt),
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

/// `progress` is `None` when the write was refused. `write_applies_late` is
/// an accepted write into a Gecko browser's `AXWebArea`, whose read-back
/// proves nothing either way until the page applies it.
fn after_unlanded_ax_write(
    progress: Option<TypedProgress>,
    write_applies_late: bool,
) -> UnlandedAxWrite {
    match progress {
        Some(TypedProgress::Unchanged | TypedProgress::Unverifiable) if write_applies_late => {
            UnlandedAxWrite::MayHaveLanded
        }
        Some(TypedProgress::Unchanged) => UnlandedAxWrite::TypeKeys(AxAttempt::Unchanged),
        Some(TypedProgress::Unverifiable) => UnlandedAxWrite::TypeKeys(AxAttempt::Unverifiable),
        None => UnlandedAxWrite::TypeKeys(AxAttempt::Rejected),
        Some(TypedProgress::Complete | TypedProgress::Partial(_) | TypedProgress::Changed) => {
            unreachable!()
        }
    }
}

fn synthesis_preflight(
    route: TextDeliveryRoute,
    requested_chars: usize,
    delay_ms: u64,
) -> Option<SynthesisRefusal> {
    if route == TextDeliveryRoute::AtomicAx {
        return None;
    }
    let per_character_ms = match route {
        TextDeliveryRoute::AtomicAx => unreachable!(),
        // PID-routed and desktop Unicode paths post one key-down and one
        // key-up, sleeping 8ms after the down and max(delay, 8) after the up.
        TextDeliveryRoute::UnicodeSynthesis => {
            KEY_DOWN_GAP_MS.saturating_add(delay_ms.max(KEY_DOWN_GAP_MS))
        }
        // Physical HID may need Shift down/up around each printable key. Use
        // that four-event worst case for a payload-independent safe bound.
        TextDeliveryRoute::PhysicalSynthesis => 24u64.saturating_add(delay_ms.max(8)),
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
            "recommended": "verify_state",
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

fn uncommitted_binding_target(
    element_ptr: Option<(usize, Option<usize>)>,
    web_content: bool,
) -> bool {
    if web_content {
        return false;
    }
    let Some((ptr, _)) = element_ptr else {
        return false;
    };
    let element = ptr as AXUIElementRef;
    let role = unsafe { copy_string_attr(element, "AXRole") }.unwrap_or_default();
    let subrole = unsafe { copy_string_attr(element, "AXSubrole") }.unwrap_or_default();
    super::set_value::is_binding_target_role(&role, &subrole)
}

fn path_has_untrusted_web_readback(path: &str) -> bool {
    path == PATH_AX || path == PATH_KEY_EVENTS || path == PATH_KEY_EVENTS_FG
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SurfaceVerification {
    verified: bool,
    untrusted_web_readback: bool,
}

fn surface_verification(
    path: &str,
    verified: bool,
    target_is_web_content: bool,
) -> SurfaceVerification {
    let untrusted_web_readback =
        verified && target_is_web_content && path_has_untrusted_web_readback(path);
    SurfaceVerification {
        verified: verified && !untrusted_web_readback,
        untrusted_web_readback,
    }
}

/// A terminal never gets a web rung's retype advice, even when its read-back is web content.
fn advises_web_rung(untrusted_web_readback: bool, is_terminal_target: bool) -> bool {
    untrusted_web_readback && !is_terminal_target
}

fn unconfirmed_advice(path: &str, is_terminal_target: bool) -> (&'static str, bool) {
    if is_terminal_target {
        (
            " — a terminal may not echo what it reads (a password prompt), so neither the \
             screen nor a screenshot can confirm it; do not type the text again.",
            false,
        )
    } else if path == PATH_KEY_EVENTS_FG {
        (" — driver could not confirm; verify via screenshot.", false)
    } else {
        (
            " — driver could not confirm the text landed; verify via screenshot, and re-call \
             with delivery_mode:\"foreground\" if it didn't.",
            true,
        )
    }
}

fn web_readback_next_rung(is_electron: bool, used_pixel_focus: bool) -> Option<&'static str> {
    match (is_electron, used_pixel_focus) {
        (true, true) => None,
        (true, false) => Some("px"),
        (false, _) => Some("page"),
    }
}

fn electron_background_ax_refusal(
    delivery_mode: super::DeliveryMode,
    has_ax_target: bool,
    used_pixel_focus: bool,
    electron_background_ax_unsafe: bool,
) -> Option<BackgroundRefusal> {
    if delivery_mode.is_foreground()
        || !has_ax_target
        || used_pixel_focus
        || !electron_background_ax_unsafe
    {
        return None;
    }
    Some(BackgroundRefusal {
        code: "background_unavailable",
        reason: "The Electron AX target cannot establish a safe exact background text route on macOS because its ancestry is web content or could not be proven native; write the field with set_value(element_token, text), use the pixel-targeted type_text form (x,y), or retry with delivery_mode:\"foreground\" if the user allows the window to come forward."
            .to_owned(),
        advice: Some("px"),
    })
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
/// `keyboard::type_text_batched`); a positive value keeps per-character pacing.
const DEFAULT_DELAY_MS: u64 = 0;

/// Pace used to retype the undelivered tail when a batched send did not land.
const RETYPE_TAIL_DELAY_MS: u64 = 30;

/// A readable field that has not grown and has not moved for this long is not
/// going to (an app ignoring synthesized keys, or web content echoing a stale
/// AXValue). Stop polling instead of burning the whole drain timeout.
const UNCHANGED_GIVE_UP: std::time::Duration = std::time::Duration::from_millis(500);

const DELIVERY_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
const DELIVERY_DRAIN_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(5);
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

/// Decide the keyboard policy for a window-addressed background `type_text`.
///
/// Gathers fresh exact-target facts once and asks the pure core:
/// - `InsertText` executes → the full ladder is `Allowed`;
/// - `InsertText` refused but the caller addressed an exact element whose
///   ancestry is proven and semantic AX executes → `SemanticOnly`;
/// - otherwise the structured refusal result is returned and no input of any
///   kind (including a px focus click) may be sent.
async fn background_keyboard_policy(
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    locked_input: bool,
) -> Result<
    (
        super::BackgroundMutationLease,
        BackgroundKeyboardPolicy,
        bool,
    ),
    ToolResult,
> {
    use cua_driver_core::background_input::{
        decide_background_input, decide_background_input_under_lock, BackgroundAction,
        BackgroundInputDecision, ExactWindowTarget,
    };
    let lease = super::acquire_background_mutation(pid).await;
    let element_guard =
        element_ptr.map(|ptr| unsafe { crate::ax::snapshot::RetainedElement::retain(ptr) });
    let target = ExactWindowTarget { pid, window_id };
    // The exact window is made key for the key post (see
    // `super::post_keys_to_window`), so a sibling window is not ambiguous.
    let action = super::window_keyboard_action(BackgroundAction::InsertText);
    let (facts, decision) = match spawn_blocking(move || {
        let element_ptr = element_guard.as_ref().map(|guard| guard.as_ptr());
        let mut source = super::LiveFactSource::new(pid, window_id, element_ptr);
        let (facts, decision, _) = cua_driver_core::background_retry::decide_with_retry(
            &mut source,
            cua_driver_core::background_retry::RetryPolicy::DEFAULT,
            |facts| {
                if locked_input {
                    decide_background_input_under_lock(target, facts, action)
                } else {
                    decide_background_input(target, facts, action)
                }
            },
        );
        (facts, decision)
    })
    .await
    {
        Ok(gathered) => gathered,
        Err(error) => {
            return Err(ToolResult::error(format!(
                "Could not gather exact-target facts for pid {pid} window {window_id}: {error}"
            )));
        }
    };
    match decision {
        BackgroundInputDecision::Execute { .. } => Ok((
            lease,
            BackgroundKeyboardPolicy::Allowed,
            locked_input && facts.screen_locked,
        )),
        BackgroundInputDecision::Refuse(refusal) => {
            let semantic_available = element_ptr.is_some()
                && decide_background_input(target, &facts, BackgroundAction::AxSemantic)
                    .is_execute();
            if semantic_available {
                Ok((
                    lease,
                    BackgroundKeyboardPolicy::SemanticOnly(refusal),
                    false,
                ))
            } else {
                Err(super::background_refusal_result(pid, window_id, &refusal))
            }
        }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TypedProgress {
    Complete,
    Partial(usize),
    Unchanged,
    Changed,
    Unverifiable,
}

fn foreground_settle_ms(pid: i32, frontmost_pid: Option<i32>) -> u64 {
    if frontmost_pid == Some(pid) {
        20
    } else {
        200
    }
}

/// Read-back verification for a keystroke rung: did the typed text actually land?
///
/// `before`/`after` are `AXValue` read from the target field before and after
/// the keystrokes. Only `Complete` positively confirms the text landed:
/// - unreadable `after` (`None`) → `Unverifiable` (Catalyst case; the agent
///   must confirm via screenshot).
/// - `after` contains the complete text → `Complete`; a terminal needs a copy
///   beyond those in `before`.
/// - empty input text → trivially `Complete`.
///
/// Otherwise classify an observable insertion without mistaking a prefix for
/// complete delivery. A positive length delta is an exact delivered-character
/// count for insert-at-cursor typing; it is capped at the request size
/// defensively. Apps that normalize input (smart quotes, autocomplete) may fail
/// the substring/length test even though something landed — we report it as
/// unverified rather than erroring, so the agent can still confirm.
fn typed_progress(
    before: Option<&str>,
    after: Option<&str>,
    text: &str,
    terminal_copies: Option<usize>,
) -> TypedProgress {
    if text.is_empty() {
        return TypedProgress::Complete;
    }
    let Some(after) = after else {
        return TypedProgress::Unverifiable;
    };
    let shown = match terminal_copies {
        Some(copies) => Some(after) != before && after.matches(text).count() > copies,
        None => after.contains(text),
    };
    if shown {
        return TypedProgress::Complete;
    }
    // Enter, Tab and Return are not characters a field keeps: they submit,
    // move focus, or reset the field (a spreadsheet Name Box jumps and
    // rewrites itself). A read-back after them says nothing about how many
    // characters landed, so a shortfall must not be reported as partial
    // delivery that the caller then retries.
    if text.contains(['\n', '\r', '\t']) {
        return TypedProgress::Unverifiable;
    }
    let Some(before) = before else {
        return TypedProgress::Unverifiable;
    };
    if after == before {
        return TypedProgress::Unchanged;
    }
    match after.chars().count().saturating_sub(before.chars().count()) {
        0 => TypedProgress::Changed,
        delivered => TypedProgress::Partial(delivered.min(text.chars().count())),
    }
}

/// Read-back verification for the `AXSelectedText` write. An insert at an
/// empty selection that leaves the value exactly as it was inserted nothing,
/// even when the value already contains the text: Chromium contenteditables
/// accept the write without applying it, and a field that already held the
/// piece elsewhere would otherwise read as complete and skip the key rung.
/// A non-empty selection replaced by equal text is a legitimate no-op, so it
/// keeps the substring verdict, as does an unreadable selection.
fn ax_insert_progress(
    before: Option<&str>,
    after: Option<&str>,
    text: &str,
    selection_was_empty: bool,
) -> TypedProgress {
    if selection_was_empty && !text.is_empty() && before.is_some() && before == after {
        return TypedProgress::Unchanged;
    }
    typed_progress(before, after, text, None)
}

/// Read the focused/target field's `AXValue`, for before/after read-back.
/// Re-fetches the focused element each call when no explicit element is given
/// (cheap, and focus is stable across our own keystrokes).
fn read_axvalue(pid: i32, element_ptr_and_idx: Option<(usize, Option<usize>)>) -> Option<String> {
    if let Some((ptr, _)) = element_ptr_and_idx {
        unsafe { copy_string_attr(ptr as AXUIElementRef, "AXValue") }
    } else if let Some(el) = unsafe { focused_element_of_pid(pid) } {
        let v = unsafe { copy_string_attr(el, "AXValue") };
        unsafe {
            CFRelease(el as _);
        }
        v
    } else {
        None
    }
}

/// Window-bound variant of [`read_axvalue`]: when no explicit element is
/// addressed and a `window_id` is known, the focused element is used ONLY when
/// its ancestry provably resolves to that exact window. A sibling window's
/// focused field must never supply before/after evidence for the requested
/// target — an unprovable focus reads as `None` (unverifiable), never as
/// sibling data. Without a window the legacy pid-global read applies.
fn read_axvalue_bound(
    pid: i32,
    element_ptr_and_idx: Option<(usize, Option<usize>)>,
    window_id: Option<u32>,
) -> Option<String> {
    if element_ptr_and_idx.is_some() {
        return read_axvalue(pid, element_ptr_and_idx);
    }
    match window_id {
        Some(wid) => unsafe {
            let el = crate::ax::exact_target::focused_element_in_window(pid, wid)?;
            let v = copy_string_attr(el, "AXValue");
            CFRelease(el as _);
            v
        },
        None => read_axvalue(pid, None),
    }
}

/// True when the addressed (or focused) AX element sits inside a web-content
/// subtree — an `AXWebArea` ancestor. That covers every Chromium / WebKit /
/// Electron rendered surface (Chrome, Safari, Slack, VS Code, X's compose box…),
/// where an AX write is echoed back through `AXValue` while the renderer/DOM
/// never observes it — so an AX read-back "confirm" there is a shim echo. A
/// browser's OWN native chrome (address bar, toolbar) has no `AXWebArea`
/// ancestor, so it stays trusted. Walks a bounded ancestor chain; each
/// `AXParent` copy is released, and it stops at the window/app boundary.
pub(super) fn target_in_web_area(
    pid: i32,
    element_ptr_and_idx: Option<(usize, Option<usize>)>,
    window_id: Option<u32>,
) -> bool {
    web_readback_is_untrusted(classify_target_web_area(
        pid,
        element_ptr_and_idx,
        window_id,
    ))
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

fn electron_background_ax_ancestry_is_unsafe(classification: WebAreaClassification) -> bool {
    !matches!(classification, WebAreaClassification::NonWebContent)
}

pub(super) fn classify_target_web_area(
    pid: i32,
    element_ptr_and_idx: Option<(usize, Option<usize>)>,
    window_id: Option<u32>,
) -> WebAreaClassification {
    use crate::ax::bindings::AXUIElementCopyAttributeValue;
    use core_foundation::base::{CFTypeRef, TCFType};
    use core_foundation::string::CFString;
    unsafe {
        // Start element: the addressed one (borrowed — do NOT release) or the
        // focused element (owned — must release when done). A window-addressed
        // request may only classify from the window's OWN focused element; a
        // pid-global focused element can belong to a same-process sibling and
        // sibling state must never vouch for the target. When window-bound
        // reacquisition fails, fail closed: report web content (untrusted
        // read-back) rather than trusting an unproven surface.
        let (start, start_owned) = match element_ptr_and_idx {
            Some((ptr, _)) => (ptr as AXUIElementRef, false),
            None => match window_id {
                Some(wid) => match crate::ax::exact_target::focused_element_in_window(pid, wid) {
                    Some(el) => (el, true),
                    None => return WebAreaClassification::WindowFocusUnavailable,
                },
                None => match focused_element_of_pid(pid) {
                    Some(el) => (el, true),
                    None => return WebAreaClassification::NonWebContent,
                },
            },
        };
        let parent_attr = CFString::new("AXParent");
        let mut cur = start;
        let mut cur_owned = start_owned;
        let mut classification = WebAreaClassification::Incomplete;
        for _ in 0..40 {
            match copy_string_attr(cur, "AXRole").as_deref() {
                Some("AXWebArea") => {
                    classification = WebAreaClassification::WebContent;
                    break;
                }
                // No web area lives above the window/app root — stop.
                Some("AXWindow") | Some("AXApplication") => {
                    classification = WebAreaClassification::NonWebContent;
                    break;
                }
                None => break,
                _ => {}
            }
            let mut parent: CFTypeRef = std::ptr::null_mut();
            let err =
                AXUIElementCopyAttributeValue(cur, parent_attr.as_concrete_TypeRef(), &mut parent);
            if cur_owned {
                CFRelease(cur as CFTypeRef);
            }
            if err != kAXErrorSuccess || parent.is_null() {
                cur = std::ptr::null_mut();
                cur_owned = false;
                break;
            }
            cur = parent as AXUIElementRef;
            cur_owned = true;
        }
        if cur_owned && !cur.is_null() {
            CFRelease(cur as CFTypeRef);
        }
        classification
    }
}

/// True when the window's own focused element is an editable field that sits
/// OUTSIDE the page's `AXWebArea` — the browser's native chrome (omnibox,
/// find bar). A paste or typed chord aimed at "the page" would land there.
/// Conservative: unknown focus, a non-editable role, or any AX failure is
/// `false`, so an unprobeable browser is never refused.
pub(super) fn window_focus_is_browser_chrome_field(pid: i32, window_id: u32) -> bool {
    unsafe {
        let Some(el) = crate::ax::exact_target::focused_element_in_window(pid, window_id) else {
            return false;
        };
        let role = copy_string_attr(el, "AXRole");
        CFRelease(el as _);
        if !matches!(
            role.as_deref(),
            Some("AXTextField") | Some("AXComboBox") | Some("AXSearchField")
        ) {
            return false;
        }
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
    crate::browser::browser_js::BrowserJs::supports(&bundle_id) || is_chromium_identity(&bundle_id)
}

/// Whether `pid` runs a Chromium renderer: a Chrome-family browser or an
/// Electron app.
pub(super) fn is_chromium_embedder(pid: i32) -> bool {
    let bundle_id = apps::bundle_id_for_pid(pid).unwrap_or_default();
    is_chromium_identity(&bundle_id) || crate::browser::electron_js::ElectronJs::is_electron(pid)
}

/// How the CGEvent rung packages text into synthetic Unicode keyboard events
/// for a non-panel target.
///
/// Every printable character is carried via `CGEventKeyboardSetUnicodeString`
/// on key code 0 with zero modifier flags rather than as a bare virtual key
/// code, so active macOS input methods (such as Pinyin, Japanese, and Korean)
/// do not compose or convert typed text, and Chromium does not drop ASCII
/// characters after a window has been frontmost and returned to the
/// background. Control characters (`\n`, `\r`, `\t`) remain real Return and
/// Tab keys.
///
/// A non-frontmost Chromium browser drops multi-UTF-16-unit `insertText:`
/// batches (routed through `ImeCommitText` in `RenderWidgetHostViewCocoa`),
/// whereas single-UTF-16-unit BMP characters are forwarded as `kChar` key
/// events and land. Non-frontmost Chromium targets therefore always use
/// [`Self::PerCharacter`], even when `delay_ms == 0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnicodeTypingMode {
    /// Batch up to `MAX_UNICODE_UNITS_PER_EVENT` UTF-16 units per event pair
    /// when `delay_ms == 0`; emit one character per pair when `delay_ms > 0`.
    BatchedWhenZero,
    /// Emit one character per event pair even when `delay_ms == 0`.
    PerCharacter,
}

/// Select [`UnicodeTypingMode`] for a non-panel target.
///
/// Only a Chromium browser whose process is not currently frontmost needs
/// [`UnicodeTypingMode::PerCharacter`] unconditionally. A frontmost Chromium
/// browser, terminals, Electron apps, and every other app keep
/// [`UnicodeTypingMode::BatchedWhenZero`].
fn unicode_typing_mode(
    bundle_id: &str,
    is_terminal_target: bool,
    target_is_frontmost: bool,
) -> UnicodeTypingMode {
    if !is_terminal_target && !target_is_frontmost && is_chromium_identity(bundle_id) {
        UnicodeTypingMode::PerCharacter
    } else {
        UnicodeTypingMode::BatchedWhenZero
    }
}

fn uses_batched_unicode(mode: UnicodeTypingMode, delay_ms: u64) -> bool {
    mode == UnicodeTypingMode::BatchedWhenZero && delay_ms == 0
}

/// Resolve whether `pid` is currently frontmost from the exact-window check
/// first, falling back to the frontmost PID and failing safe to `false` when
/// neither is available.
fn is_target_frontmost(front_matches: Option<bool>, frontmost_pid: Option<i32>, pid: i32) -> bool {
    front_matches.unwrap_or(frontmost_pid == Some(pid))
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

/// Copy an attribute's raw value (+1 retained), whatever its type.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef`; the caller releases the
/// returned value.
unsafe fn copy_raw_attr(
    element: AXUIElementRef,
    name: &str,
) -> Option<core_foundation::base::CFTypeRef> {
    use core_foundation::{base::TCFType, string::CFString};
    let attr = CFString::new(name);
    let mut value: core_foundation::base::CFTypeRef = std::ptr::null();
    let err = crate::ax::bindings::AXUIElementCopyAttributeValue(
        element,
        attr.as_concrete_TypeRef(),
        &mut value,
    );
    (err == kAXErrorSuccess && !value.is_null()).then_some(value)
}

/// Set an attribute to a raw value previously read with [`copy_raw_attr`].
///
/// # Safety
///
/// `element` and `value` must be valid for the duration of the call.
unsafe fn set_raw_attr(
    element: AXUIElementRef,
    name: &str,
    value: core_foundation::base::CFTypeRef,
) {
    use core_foundation::{base::TCFType, string::CFString};
    let attr = CFString::new(name);
    let _ = crate::ax::bindings::AXUIElementSetAttributeValue(
        element,
        attr.as_concrete_TypeRef(),
        value,
    );
}

/// After an activation, wait until WindowServer has kept `window_id`'s
/// process front for [`FRONT_SETTLE_STABLE`], bounded by
/// [`FRONT_SETTLE_TIMEOUT`]. Returns whether it settled.
fn await_front_settled(pid: i32, window_id: u32) -> bool {
    let deadline = std::time::Instant::now() + FRONT_SETTLE_TIMEOUT;
    let mut since: Option<std::time::Instant> = None;
    loop {
        let now = std::time::Instant::now();
        if crate::input::skylight::front_process_matches(pid, window_id) == Some(true) {
            if now.duration_since(*since.get_or_insert(now)) >= FRONT_SETTLE_STABLE {
                return true;
            }
        } else {
            since = None;
        }
        if now >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

const FRONT_SETTLE_STABLE: std::time::Duration = std::time::Duration::from_millis(250);
const FRONT_SETTLE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);

/// Type via CGEvent keystrokes at the current insertion point, then verify by
/// read-back. `type_text` is deliberately non-idempotent: it must never clear
/// an existing value merely because AX cannot read that value back.
///
/// With `exact_keys_window`, no key is sent while another window of the app
/// holds the focus, since the pid-routed keys would reach it instead. A send
/// stopped that way is an error that says whether part of the text went out.
#[allow(clippy::too_many_arguments)]
fn cgevent_type_verified(
    pid: i32,
    text: &str,
    delay_ms: u64,
    before: Option<&str>,
    element_ptr_and_idx: Option<(usize, Option<usize>)>,
    settle_ms: u64,
    window_id: Option<u32>,
    is_terminal_target: bool,
    exact_keys_window: Option<u32>,
) -> anyhow::Result<(bool, Option<usize>)> {
    // Every key press first checks that no sibling window holds the focus; a
    // send stopped that way returns how many characters it posted.
    let bundle_id = (!is_terminal_target).then(|| bundle_id_of(pid));
    let send = |text: &str, delay_ms: u64| {
        // AX focus and read-back stay with the host even when AppKit receives
        // the keys. A sheet the Open and Save Panel Service draws takes them
        // in that process; stop if the particular sheet goes away.
        let window = exact_keys_window.or(window_id);
        let panel = crate::windows::PanelRoute::find(
            pid,
            window,
            /*sheet_only=*/ exact_keys_window.is_none(),
        );
        if let Some(route) = panel {
            return crate::input::keyboard::type_text_while(
                route.recipient,
                text,
                delay_ms,
                || route.holds(pid, window),
            )
            .map(|sent| (sent, delay_ms == 0));
        }
        // Read live WindowServer frontmost state right before posting (after
        // any foreground settle sleep). A non-frontmost Chromium browser drops
        // multi-UTF-16-unit batches, so it gets one Unicode character per event
        // pair (see `UnicodeTypingMode`).
        let bundle_id = bundle_id.as_deref().unwrap_or_default();
        let target_is_frontmost = if !is_terminal_target && is_chromium_identity(bundle_id) {
            let front_matches =
                window.and_then(|wid| crate::input::skylight::front_process_matches(pid, wid));
            let front_pid = if front_matches.is_none() {
                apps::frontmost_pid()
            } else {
                None
            };
            is_target_frontmost(front_matches, front_pid, pid)
        } else {
            false
        };
        let mode = unicode_typing_mode(bundle_id, is_terminal_target, target_is_frontmost);
        let batched = uses_batched_unicode(mode, delay_ms);
        let sent = match (exact_keys_window, mode) {
            (Some(wid), UnicodeTypingMode::PerCharacter) => {
                crate::input::keyboard::type_text_while_chars(pid, text, delay_ms, || {
                    !crate::input::skylight::sibling_window_focused(pid, wid)
                })?
            }
            (Some(wid), UnicodeTypingMode::BatchedWhenZero) => {
                crate::input::keyboard::type_text_while(pid, text, delay_ms, || {
                    !crate::input::skylight::sibling_window_focused(pid, wid)
                })?
            }
            (None, UnicodeTypingMode::PerCharacter) => {
                crate::input::keyboard::type_text_while_chars(pid, text, delay_ms, || true)?
            }
            (None, UnicodeTypingMode::BatchedWhenZero) => {
                crate::input::keyboard::type_text_while(pid, text, delay_ms, || true)?
            }
        };
        Ok((sent, batched))
    };
    // Focus the target element so the keystrokes land in IT. Critical in
    // foreground mode: a freshly-fronted window's keyboard focus may be on the
    // search box or nowhere, so without this the text goes into the void (or the
    // wrong field).
    //
    // Ordering matters as much as the write itself. `with_foreground_assist` has
    // already waited for the activation to land, so AppKit has installed the
    // window's remembered first responder by now and this write lands *after*
    // it rather than being clobbered by it. The focus write is re-applied for up
    // to 200ms, which covers apps that install their responder slightly late.
    //
    // Keystrokes go to whatever holds the app's keyboard focus, not to the
    // target. A target that cannot take focus (a toolbar button) is refused
    // before any key is posted, exactly as press_key refuses it: typing anyway
    // put the text into the field that did hold focus (Chrome's address bar),
    // and the target's unchanged read-back then asked for a retype or a
    // foreground retry that typed it there a second time.
    let confirm_key_focus = || {
        crate::input::ax_actions::with_confirmed_key_focus(
            element_ptr_and_idx.map(|(ptr, _)| ptr),
            |ptr| {
                let _ = crate::input::ax_actions::focus_element(ptr);
                Ok(())
            },
            |ptr| crate::input::ax_actions::element_has_keyboard_focus(pid, ptr),
            || Ok(()),
        )
    };
    confirm_key_focus()?;
    // First-keystroke settle (foreground rung only — caller passes `settle_ms > 0`).
    // Even once the window is front and the element focused, the surface isn't
    // ready to accept input for a few tens of ms, so the FIRST synthesized
    // character gets eaten: typing "i love u" rendered "love u" (the leading
    // "i " was dropped). A short sleep here covers that. Background/terminal call
    // sites pass 0 — they have no front transition and must not pay this latency.
    if settle_ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(settle_ms));
        // AppKit can install another first responder during the settle.
        confirm_key_focus()?;
    }
    let (sent, batched) = send(text, delay_ms)?;
    if let Some(wid) = exact_keys_window.filter(|_| sent < text.chars().count()) {
        return Err(crate::input::skylight::sibling_focus_refusal(
            pid,
            wid,
            sent > 0,
        ));
    }

    // CGEvent posting is asynchronous with respect to the renderer. In
    // particular, Chromium can acknowledge the posting process while a long
    // tail remains queued. Poll the AX value until the complete payload is
    // visible instead of treating any growth as success. If the deadline
    // expires after observable growth, surface the exact partial count.
    let deadline = std::time::Instant::now() + DELIVERY_DRAIN_TIMEOUT;
    let outcome = await_typed_delivery(
        before,
        text,
        is_terminal_target,
        deadline,
        || read_axvalue_bound(pid, element_ptr_and_idx, window_id),
        || target_in_web_area(pid, element_ptr_and_idx, window_id),
    );
    // A batched send that a native field only partly took (an app that reads
    // just the first character of a multi-character event) is finished one
    // paced key at a time from where it stopped. Web content and terminals never
    // take this branch: their read-back cannot prove how much landed, so a
    // retype could duplicate text.
    if batched {
        let web = || target_in_web_area(pid, element_ptr_and_idx, window_id);
        if let Some(done) = retype_from(outcome, text.chars().count(), is_terminal_target, web) {
            let after = read_axvalue_bound(pid, element_ptr_and_idx, window_id);
            if !appends_prefix(before, after.as_deref(), text, done) {
                return Ok((false, None));
            }
            // The first batch already went out, so lost focus reports the
            // partial delivery instead of a refusal.
            if confirm_key_focus().is_err() {
                return Ok(outcome);
            }
            let tail: String = text.chars().skip(done).collect();
            let (sent, _) = send(&tail, RETYPE_TAIL_DELAY_MS)?;
            if let Some(wid) = exact_keys_window.filter(|_| sent < tail.chars().count()) {
                return Err(crate::input::skylight::sibling_focus_refusal(
                    pid, wid, true,
                ));
            }
            let deadline = std::time::Instant::now() + DELIVERY_DRAIN_TIMEOUT;
            return Ok(await_typed_delivery(
                before,
                text,
                is_terminal_target,
                deadline,
                || read_axvalue_bound(pid, element_ptr_and_idx, window_id),
                || false,
            ));
        }
    }
    Ok(reported(outcome, is_terminal_target))
}

fn reported(outcome: (bool, Option<usize>), is_terminal_target: bool) -> (bool, Option<usize>) {
    let (verified, delivered) = outcome;
    (
        verified,
        delivered.filter(|_| verified || !is_terminal_target),
    )
}

/// Where a batched send resumes in a native field; web content and terminals are never retyped.
fn retype_from(
    outcome: (bool, Option<usize>),
    total: usize,
    is_terminal_target: bool,
    is_web: impl FnOnce() -> bool,
) -> Option<usize> {
    let (false, Some(done)) = outcome else {
        return None;
    };
    (done > 0 && done < total && !is_terminal_target && !is_web()).then_some(done)
}

fn appends_prefix(before: Option<&str>, after: Option<&str>, text: &str, done: usize) -> bool {
    let (Some(before), Some(after)) = (before, after) else {
        return false;
    };
    after
        .strip_prefix(before)
        .is_some_and(|added| added.chars().eq(text.chars().take(done)))
}

fn await_typed_delivery(
    before: Option<&str>,
    text: &str,
    terminal: bool,
    deadline: std::time::Instant,
    read_value: impl FnMut() -> Option<String>,
    is_web: impl FnOnce() -> bool,
) -> (bool, Option<usize>) {
    await_typed_delivery_on(
        before,
        text,
        terminal,
        deadline,
        read_value,
        is_web,
        std::time::Instant::now,
    )
}

fn await_typed_delivery_on(
    before: Option<&str>,
    text: &str,
    terminal: bool,
    deadline: std::time::Instant,
    mut read_value: impl FnMut() -> Option<String>,
    is_web: impl FnOnce() -> bool,
    mut now: impl FnMut() -> std::time::Instant,
) -> (bool, Option<usize>) {
    let terminal_copies =
        terminal.then(|| before.map_or(usize::MAX, |before| before.matches(text).count()));
    let mut best_partial = None;
    let mut last_value = None;
    let mut still_since = now();
    let mut deadline = deadline;
    loop {
        let after = read_value();
        let progress = typed_progress(before, after.as_deref(), text, terminal_copies);
        if last_value.is_some() && after != last_value {
            still_since = now();
        }
        last_value = after;
        match progress {
            TypedProgress::Complete => return (true, Some(text.chars().count())),
            TypedProgress::Partial(delivered) => {
                best_partial =
                    Some(best_partial.map_or(delivered, |best: usize| best.max(delivered)));
            }
            TypedProgress::Unverifiable => return (false, None),
            TypedProgress::Changed => best_partial = None,
            TypedProgress::Unchanged => {
                // A stale read can echo the original value after a prefix.
                // Keep waiting for the rest of the text in that case.
                best_partial.get_or_insert(0);
            }
        }
        if best_partial.unwrap_or(0) == 0 && now().duration_since(still_since) >= UNCHANGED_GIVE_UP
        {
            deadline = now();
        }
        if now() >= deadline {
            if best_partial == Some(0) && is_web() {
                best_partial = None;
            }
            return (false, best_partial);
        }
        std::thread::sleep(DELIVERY_DRAIN_POLL_INTERVAL);
    }
}

/// How `type_text_blocking` may deliver: the requested mode, the addressed
/// window, and the background keyboard policy decided for it.
struct KeyboardRoute {
    delivery_mode: super::DeliveryMode,
    window_id: Option<u32>,
    keyboard_policy: BackgroundKeyboardPolicy,
    /// The caller chose where the text goes: an `element_token`, or `x,y`
    /// that pixel-focused a field first.
    explicit_target: bool,
    /// The addressed window was confirmed as the app's key window before this
    /// call. An app that is not active reports no focused element even then
    /// (LibreOffice), so a missing focus is not a reason to refuse.
    key_window_confirmed: bool,
    /// Whether keys may reach an OS security or consent prompt.
    prompt: PromptInput,
    /// The session is locked and the caller passed `locked_input`: the keys go
    /// to the app's key window as it was, with no key-window records and no
    /// focused element to read.
    under_lock: bool,
}

/// `locked_input` under a lock: pid-routed keys only, with no AX write or
/// read-back, each chunk sent only while [`super::locked_keys_may_send`] holds.
/// The keys reach the app's key window as it was before the lock.
fn type_text_under_lock(
    pid: i32,
    window_id: u32,
    text: &str,
    delay_ms: u64,
    is_terminal_target: bool,
) -> anyhow::Result<TypeTextDelivery> {
    let total = text.chars().count();
    if let Some(refusal) = synthesis_preflight(TextDeliveryRoute::UnicodeSynthesis, total, delay_ms)
    {
        return Ok(TypeTextDelivery::SynthesisRefused {
            path: PATH_KEY_EVENTS,
            refusal,
            ax_attempt: AxAttempt::NotAttempted,
        });
    }
    let sent = crate::input::keyboard::type_text_while(pid, text, delay_ms, || {
        super::locked_keys_may_send(pid, window_id)
    })?;
    if sent < total {
        anyhow::bail!(
            "sent {sent} of {total} characters: {}",
            super::LOCKED_KEYS_STOPPED
        );
    }
    Ok(TypeTextDelivery::Typed(locked_outcome(
        is_terminal_target,
        delay_ms,
    )))
}

fn locked_outcome(is_terminal_target: bool, delay_ms: u64) -> TypeTextOutcome {
    let detail = if is_terminal_target {
        format!(" via CGEvent (terminal emulator, {delay_ms}ms delay)")
    } else {
        format!(" via CGEvent ({delay_ms}ms delay)")
    };
    TypeTextOutcome {
        detail,
        path: PATH_KEY_EVENTS,
        verified: false,
        delivered_chars: None,
    }
}

/// Best-effort-background ladder for `type_text`.
///
/// - `delivery_mode == Background` (default): AX insert → read-back; on a
///   silent/unreadable accept, CGEvent keystrokes → read-back. Never fronts.
/// - `delivery_mode == Foreground`: the agent's explicit last resort — briefly
///   front `window_id`, insert at the current cursor, restore, then read-back.
///
/// Returns `(detail, path, verified)`. `verified` is `true` only when a
/// read-back positively confirmed the text; `false` means the agent must
/// confirm via screenshot (and, for background, can escalate to foreground).
fn type_text_blocking(
    pid: i32,
    text: &str,
    element_ptr_and_idx: Option<(usize, Option<usize>)>,
    delay_ms: u64,
    is_terminal_target: bool,
    route: KeyboardRoute,
) -> anyhow::Result<TypeTextDelivery> {
    if let Some(wid) = route.window_id.filter(|_| route.under_lock) {
        return type_text_under_lock(pid, wid, text, delay_ms, is_terminal_target);
    }
    // kitty takes background plain text as an AXValue write, which needs no
    // key window, so it goes before the key-window scope below. Only a write
    // AX refused outright continues to the key route.
    if is_terminal_target
        && !route.delivery_mode.is_foreground()
        && crate::terminal::takes_ax_value_input(&bundle_id_of(pid), text)
    {
        let view = unsafe { kitty_text_view(pid, element_ptr_and_idx, route.window_id) };
        if let KittyDelivery::Ax(outcome) = kitty_delivery(view.as_ref(), text) {
            return Ok(TypeTextDelivery::Typed(outcome));
        }
    }
    // A window-addressed background insert first makes that window the app's
    // key window, proven by re-reading the app's focused window, BEFORE the
    // focused element is read or any key is posted. Unconfirmed: refuse
    // (CUA-1767: with Find & Replace open the keys went into its Find field).
    let _scope = if !route.delivery_mode.is_foreground()
        && matches!(route.keyboard_policy, BackgroundKeyboardPolicy::Allowed)
    {
        match super::key_scope(pid, route.window_id) {
            Ok(scope) => scope,
            Err(reason) => {
                return Ok(TypeTextDelivery::Refused(BackgroundRefusal {
                    code: super::WINDOW_NOT_KEY,
                    reason,
                    advice: Some("foreground"),
                }))
            }
        }
    } else {
        None
    };
    let route = KeyboardRoute {
        key_window_confirmed: _scope.is_some(),
        ..route
    };
    type_text_in_key_window(
        pid,
        text,
        element_ptr_and_idx,
        delay_ms,
        is_terminal_target,
        route,
    )
}

fn type_text_in_key_window(
    pid: i32,
    text: &str,
    element_ptr_and_idx: Option<(usize, Option<usize>)>,
    delay_ms: u64,
    is_terminal_target: bool,
    route: KeyboardRoute,
) -> anyhow::Result<TypeTextDelivery> {
    let KeyboardRoute {
        delivery_mode,
        window_id,
        keyboard_policy,
        explicit_target,
        key_window_confirmed,
        prompt,
        under_lock: _,
    } = route;
    // Original field value before any rung drives read-back verification only.
    // An unreadable value is not evidence that the field is empty — and for a
    // window-addressed request it must come from the exact target window,
    // never a same-process sibling.
    // A background terminal insert has no semantic AX rung here (kitty's
    // AXValue write already ran in `type_text_blocking`): when the
    // exact-target decision restricted this request to semantic-only, there
    // is nothing safe to run, and an over-budget synthesis cannot start. Both
    // refusals need no read of the target, so they come before any AX call.
    if is_terminal_target && !delivery_mode.is_foreground() {
        if let BackgroundKeyboardPolicy::SemanticOnly(refusal) = &keyboard_policy {
            return Ok(TypeTextDelivery::Refused(refusal.clone()));
        }
        if let Some(refusal) = synthesis_preflight(
            TextDeliveryRoute::UnicodeSynthesis,
            text.chars().count(),
            delay_ms,
        ) {
            return Ok(TypeTextDelivery::SynthesisRefused {
                path: PATH_KEY_EVENTS,
                refusal,
                ax_attempt: AxAttempt::NotAttempted,
            });
        }
    }
    let before = read_axvalue_bound(pid, element_ptr_and_idx, window_id);

    // --- Foreground rung: explicit agent request (skip AX/background ladder). ---
    if delivery_mode.is_foreground() {
        let key_forwarder_target = crate::input::keyboard::key_forwarder_for_pid(pid).is_some();
        if let Some(refusal) = synthesis_preflight(
            if key_forwarder_target {
                TextDeliveryRoute::PhysicalSynthesis
            } else {
                TextDeliveryRoute::UnicodeSynthesis
            },
            text.chars().count(),
            delay_ms,
        ) {
            return Ok(TypeTextDelivery::SynthesisRefused {
                path: if window_id.is_some() {
                    PATH_KEY_EVENTS_FG
                } else {
                    PATH_KEY_EVENTS
                },
                refusal,
                ax_attempt: AxAttempt::NotAttempted,
            });
        }
        // Settle between front+focus and the first keystroke — see the
        // "i love u" -> "love u" first-char-drop note in cgevent_type_verified.
        // A target that was already frontmost pays only 20ms for element-focus
        // settling. Focus-proxy clients that were just activated need longer:
        // an RDP client (Microsoft Windows App) re-arms its keyboard grab with
        // the remote host over hundreds of ms, so at 60ms every keystroke was
        // dropped. 200ms covers that re-grab without penalizing an already
        // armed interactive stream on every text chunk.
        let foreground_settle_ms = foreground_settle_ms(pid, apps::frontmost_pid());
        // The caller's early AXEnabled read skips a foreground call into a
        // background app; read it here, after activation, before any key.
        let ensure_enabled = || match element_ptr_and_idx {
            Some((ptr, _)) => crate::input::ax_actions::ensure_ax_action_enabled_after_activation(
                ptr,
                "type_text",
            ),
            None => Ok(()),
        };
        let prepare_key_target = |element: Option<(usize, Option<usize>)>| -> anyhow::Result<()> {
            ensure_enabled()?;
            let confirm_key_focus = || {
                crate::input::ax_actions::with_confirmed_key_focus(
                    element.map(|(ptr, _)| ptr),
                    |ptr| {
                        let _ = crate::input::ax_actions::focus_element(ptr);
                        Ok(())
                    },
                    |ptr| crate::input::ax_actions::element_has_keyboard_focus(pid, ptr),
                    || Ok(()),
                )
            };
            confirm_key_focus()?;
            if foreground_settle_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(foreground_settle_ms));
                confirm_key_focus()?;
            }
            Ok(())
        };
        let do_type = |element: Option<(usize, Option<usize>)>,
                       settle_ms: u64,
                       exact_keys_window: Option<u32>| {
            cgevent_type_verified(
                pid,
                text,
                delay_ms,
                before.as_deref(),
                element,
                settle_ms,
                window_id,
                is_terminal_target,
                exact_keys_window,
            )
        };
        let ((verified, delivered_chars), fronted) = match window_id {
            Some(wid) if key_forwarder_target => {
                // Screen Sharing and the iOS Simulator forward physical HID
                // transitions to the guest. PID-routed Unicode events all
                // carry keycode 0 (the A key), so a guest sees "aaaa";
                // modifier flags alone likewise turn Cmd+V into plain "v"
                // (Screen Sharing). The explicit foreground rung may
                // safely use the global HID queue while the exact target is
                // guarded and restored.
                crate::input::skylight::with_foreground_hid_activation_prepared(
                    pid as libc::pid_t,
                    wid,
                    || prepare_key_target(element_ptr_and_idx),
                    || crate::input::keyboard::type_text_physical_global(prompt, text, delay_ms),
                )?;
                ((false, None), true)
            }
            Some(wid) if is_browser_pid(pid) => {
                // A browser needs a real activation, and its text focus kept.
                // A SkyLight front alone is not a Cocoa activation: the
                // omnibox suggestion window hands the front back to the
                // previous app and the rest of the string is lost. A Cocoa
                // activation re-installs the window's remembered first
                // responder (the page), so keys typed after it miss the
                // omnibox. "file:///…/archive-access.log" arrived as
                // "file://g" (bench CDB-G04, CUA-1223). So: remember the
                // focused field, activate exactly as bring_to_front does, wait
                // until the front holds, put focus back on the field, type,
                // then ask the previous app to take activation back. macOS may
                // refuse that from a background process and leave the browser
                // front, as it already did after a foreground omnibox Return.
                let previous_pid = apps::frontmost_pid().filter(|previous| *previous != pid);
                let remembered = match element_ptr_and_idx {
                    Some(_) => None,
                    None => unsafe { crate::ax::exact_target::focused_element_in_window(pid, wid) },
                };
                // The caret or selection (cmd+L selects the whole URL) is
                // part of what activation resets: keep it too.
                let selection = remembered
                    .and_then(|element| unsafe { copy_raw_attr(element, SELECTED_RANGE) });
                super::bring_to_front::activate_exact_window_blocking(pid, wid);
                await_front_settled(pid, wid);
                let mut typed_delivery = (false, None);
                let fronted = crate::input::skylight::with_foreground_assist_prepared(
                    pid as libc::pid_t,
                    wid,
                    || {
                        if let Some(element) = remembered {
                            let _ = crate::input::ax_actions::focus_element(element as usize);
                            if let Some(selection) = selection {
                                unsafe { set_raw_attr(element, SELECTED_RANGE, selection) };
                            }
                        }
                        prepare_key_target(element_ptr_and_idx)
                    },
                    || {
                        // The remembered field is focused again; the read-back
                        // follows the focused element.
                        typed_delivery = do_type(element_ptr_and_idx, 0, Some(wid))?;
                        Ok(())
                    },
                );
                unsafe {
                    if let Some(selection) = selection {
                        CFRelease(selection);
                    }
                    if let Some(element) = remembered {
                        CFRelease(element as core_foundation::base::CFTypeRef);
                    }
                }
                if let Some(previous_pid) = previous_pid {
                    super::bring_to_front::reactivate_application(previous_pid);
                }
                (typed_delivery, fronted?)
            }
            Some(wid) => {
                // Front → type → restore. The closure returns the read-back
                // result; with_foreground_assist returns whether it actually
                // fronted (Ok(false) when the fronting SPIs are unavailable —
                // the keystrokes still ran, just as background input). Either
                // way no key is sent while a sibling window keeps the focus.
                let mut typed_delivery = (false, None);
                let fronted = crate::input::skylight::with_foreground_assist_prepared(
                    pid as libc::pid_t,
                    wid,
                    || {
                        // Making the window key alone can leave a sibling
                        // document focused.
                        if crate::input::skylight::sibling_window_focused(pid, wid) {
                            crate::input::skylight::focus_exact_window(pid, wid);
                        }
                        prepare_key_target(element_ptr_and_idx)
                    },
                    || {
                        typed_delivery = do_type(element_ptr_and_idx, 0, Some(wid))?;
                        Ok(())
                    },
                )?;
                (typed_delivery, fronted)
            }
            // No window to front — best-effort background keystrokes instead.
            None => {
                ensure_enabled()?;
                (
                    do_type(element_ptr_and_idx, foreground_settle_ms, None)?,
                    false,
                )
            }
        };
        // Only claim the `_fg` path when a front actually happened; when no
        // foregrounding occurred (no window, or SPIs unavailable) these were
        // background keystrokes and `path` must say so honestly.
        return Ok(TypeTextDelivery::Typed(TypeTextOutcome {
            detail: format!(" via foreground keystrokes ({delay_ms}ms delay)"),
            path: if fronted {
                PATH_KEY_EVENTS_FG
            } else {
                PATH_KEY_EVENTS
            },
            delivered_chars,
            verified,
        }));
    }

    // --- Background rung 0: terminal emulator → CGEvent only (AX is dropped). ---
    if is_terminal_target {
        // The semantic-only and synthesis-budget refusals already ran before
        // the read-back above.
        tracing::debug!(
            "type_text: pid {pid} is a terminal emulator; skipping AX value-set, \
             using CGEvent key-event synthesis"
        );
        let (verified, delivered_chars) = cgevent_type_verified(
            pid,
            text,
            delay_ms,
            before.as_deref(),
            element_ptr_and_idx,
            /*settle_ms=*/ 0,
            window_id,
            true,
            None,
        )?;
        return Ok(TypeTextDelivery::Typed(TypeTextOutcome {
            detail: format!(" via CGEvent (terminal emulator, {delay_ms}ms delay)"),
            path: PATH_KEY_EVENTS,
            verified,
            delivered_chars,
        }));
    }

    // --- Background rung 1: AX SelectedText write (element or focused). ---
    // Without an explicit element, a window-addressed request may only write
    // to the focused element when it provably belongs to the exact target
    // window — a sibling window's focused field is not the requested target.
    let mut ax_target: Option<(AXUIElementRef, bool, Option<usize>)> = match element_ptr_and_idx {
        Some((ptr, idx)) => Some((ptr as AXUIElementRef, /*owns=*/ false, idx)),
        None => match window_id {
            Some(wid) => unsafe { crate::ax::exact_target::focused_element_in_window(pid, wid) }
                .map(|el| (el, /*owns=*/ true, None)),
            None => {
                unsafe { focused_element_of_pid(pid) }.map(|el| (el, /*owns=*/ true, None))
            }
        },
    };
    // Untargeted background text goes to whatever the window has focused.
    // When that is not a text input (a Finder list, say), key events do not
    // type: they drive the view instead (Finder's type-to-select moved the
    // selection to another file, and the next Return renamed the wrong
    // item). Refuse before anything is sent.
    if !explicit_target && window_id.is_some() {
        // A sheet the Open and Save Panel Service draws has its field in that
        // process, so the app's own focus is no evidence about where the keys
        // go. They go to the service; the service's focus is what counts.
        let panel_takes_keys = crate::windows::PanelRoute::find(pid, window_id, true)
            .is_some_and(|route| panel_focus_may_take_text(route.recipient));
        if panel_takes_keys {
            if let Some((element, true, _)) = ax_target.take() {
                unsafe { CFRelease(element as _) };
            }
        }
        let accepts_text = if panel_takes_keys {
            true
        } else {
            match ax_target {
                Some((element, owns, _)) => unsafe {
                    let role = copy_string_attr(element, "AXRole").unwrap_or_default();
                    if focused_accepts_text(element, &role) {
                        true
                    } else if owns
                        && role == "AXWindow"
                        && canvas_window_accepts_keys(
                            key_window_confirmed,
                            &bundle_id_of(pid),
                            element,
                        )
                    {
                        // The canvas has no AX insertion target. Keep the caret and
                        // take the same key route as a window with absent focus.
                        CFRelease(element as _);
                        ax_target = None;
                        true
                    } else {
                        (is_editor_surface_role(&role)
                            && editor_surface_accepts_keys(&role, &bundle_id_of(pid)))
                            || target_in_web_area(pid, Some((element as usize, None)), window_id)
                    }
                },
                // No focused element, but the window is the confirmed key window:
                // post the keys to it, as press_key does.
                None => unfocused_window_accepts_keys(key_window_confirmed, &bundle_id_of(pid)),
            }
        };
        if !accepts_text {
            if let Some((element, true, _)) = ax_target {
                unsafe { CFRelease(element as _) };
            }
            return Ok(TypeTextDelivery::Refused(no_focused_text_input_refusal(
                ax_target.is_some(),
            )));
        }
    }

    // LibreOffice aborts inside its own accessibility insert
    // (`ImpEditEngine::ImpInsertText`) when an `AXSelectedText` write replaces
    // a selection in an edit field such as Calc's formula-bar input line, and
    // now and then on a plain insert (#7552). Keys posted to its window edit
    // the same field safely (#7186), so the AX write is skipped there.
    let ax_insert_safe = ax_target.is_none()
        || ax_selected_text_insert_is_safe(crate::input::pointer_toolkit::detect(pid));
    let ax_target = match ax_target {
        Some((element, owns, _)) if !ax_insert_safe => {
            if owns {
                unsafe { CFRelease(element as _) };
            }
            tracing::debug!(
                "type_text: pid {pid} is LibreOffice (VCL); skipping the AXSelectedText \
                 insert, which aborts it (#7552)"
            );
            None
        }
        target => target,
    };

    let mut ax_attempt = AxAttempt::NotAttempted;
    if let Some((element, owns, idx_opt)) = ax_target {
        let role = unsafe { copy_string_attr(element, "AXRole") }.unwrap_or_default();
        let title = unsafe { copy_string_attr(element, "AXTitle") }.unwrap_or_default();
        // The Return goes out as a pid-routed key, which a semantic-only
        // request may not send.
        let submit_body = matches!(keyboard_policy, BackgroundKeyboardPolicy::Allowed)
            .then(|| single_line_submit_body(&role, text))
            .flatten();
        let ax_text = submit_body.unwrap_or(text);
        // What a full insert of the line must leave in the field, from the
        // value and selection read just before the write.
        let pre_write = submit_body.and_then(|_| unsafe { copy_string_attr(element, "AXValue") });
        let expected_after_submit =
            submit_body
                .zip(pre_write.as_deref())
                .and_then(|(body, value)| {
                    let (location, length) = unsafe { selected_range(element)? };
                    replace_utf16_range(value, location, length, body)
                });
        let selection_was_empty =
            unsafe { selected_range(element) }.is_some_and(|(_, length)| length == 0);
        let err = unsafe { set_string_attr(element, "AXSelectedText", ax_text) };
        // Classify the atomic write before considering synthesis. Complete AX
        // delivery returns immediately. Partial delivery is surfaced as such
        // instead of appending the full payload again. When synthesis would
        // exceed its transport-safe budget, rejected/unchanged AX writes fail
        // safely and unreadable AX state is reported as indeterminate.
        let after = unsafe { copy_string_attr(element, "AXValue") };
        let ax_progress = if err == kAXErrorSuccess {
            Some(ax_insert_progress(
                before.as_deref(),
                after.as_deref(),
                ax_text,
                selection_was_empty,
            ))
        } else {
            None
        };
        // AXValue is not renderer evidence in web content. An unchanged or
        // unreadable echo there cannot prove that zero characters landed, so
        // blind retry is unsafe even though no synthesis has run yet.
        let write_applies_late =
            matches!(
                ax_progress,
                Some(TypedProgress::Unchanged | TypedProgress::Unverifiable)
            ) && target_in_web_area(pid, Some((element as usize, idx_opt)), window_id)
                && crate::apps::bundle_id_for_pid(pid)
                    .as_deref()
                    .is_some_and(applies_write_before_axvalue_updates);
        // An AX insert bypasses NSTextView's edit model, so a document is
        // not marked edited and would never save the new text (DS-07).
        let document = if ax_progress == Some(TypedProgress::Complete) {
            unsafe { crate::document_edit::ensure_marked_after_ax_write(pid, element, false) }
        } else {
            crate::document_edit::DocumentEdited::NotADocument
        };
        // Only a read-back equal to the selection replaced by the whole line
        // earns a submit: a field that already held the line, or a partial
        // write that happens to complete a matching value, does not. When the
        // full insert would leave the value as it was (the selection already
        // was the line), a no-op write looks the same, so it does not either.
        let insert_observed = ax_progress == Some(TypedProgress::Complete)
            && submit_read_back_matches(
                pre_write.as_deref(),
                expected_after_submit.as_deref(),
                after.as_deref(),
            );
        // The field accepted the write but it is not proven to have left the
        // field untouched: part of the line may have landed, so typing it
        // again as keys (with its Return) could submit a mangled value.
        let submit_write_unconfirmed = submit_body.is_some()
            && err == kAXErrorSuccess
            && ax_progress != Some(TypedProgress::Complete)
            && !write_left_field_untouched(pre_write.as_deref(), after.as_deref());
        // Return is a pid-routed key: it reaches whichever field has focus,
        // so it goes out only once the written field is confirmed focused.
        let return_reaches_field = insert_observed && {
            let _ = crate::input::ax_actions::focus_element(element as usize);
            crate::input::ax_actions::element_has_keyboard_focus(pid, element as usize)
        };
        if owns {
            unsafe {
                CFRelease(element as _);
            }
        }
        if ax_progress == Some(TypedProgress::Complete) {
            let idx_str = idx_opt.map(|i| format!(" [{i}]")).unwrap_or_default();
            let submitted = match submit_body {
                Some(_) if return_reaches_field => {
                    crate::input::keyboard::type_text_with_delay(pid, "\n", 0)?;
                    ", then pressed Return"
                }
                Some(body) => {
                    let reason = if insert_observed {
                        "the field does not hold keyboard focus"
                    } else {
                        "the field did not read back the inserted line"
                    };
                    return Ok(TypeTextDelivery::Typed(TypeTextOutcome {
                        detail: format!(
                            " into{idx_str} {role} \"{title}\"; Return was not sent because \
                             {reason}"
                        ),
                        path: PATH_AX,
                        verified: false,
                        // Without proof the line landed, no count is claimed.
                        delivered_chars: insert_observed.then(|| body.chars().count()),
                    }));
                }
                None => "",
            };
            return Ok(TypeTextDelivery::Typed(TypeTextOutcome {
                detail: format!(
                    " into{idx_str} {role} \"{title}\"{}{submitted}",
                    document.note().trim_end_matches('.')
                ),
                path: PATH_AX,
                verified: true,
                delivered_chars: Some(text.chars().count()),
            }));
        }
        if submit_write_unconfirmed {
            let idx_str = idx_opt.map(|i| format!(" [{i}]")).unwrap_or_default();
            return Ok(TypeTextDelivery::Typed(TypeTextOutcome {
                detail: format!(
                    " via AX write into{idx_str} {role} \"{title}\", which did not read back \
                     the inserted line; Return was not sent"
                ),
                path: PATH_AX,
                verified: false,
                delivered_chars: None,
            }));
        }
        let idx_str = idx_opt.map(|i| format!(" [{i}]")).unwrap_or_default();
        if let Some(outcome) =
            unconfirmed_ax_write(ax_progress, &format!("{idx_str} {role} \"{title}\""))
        {
            return Ok(TypeTextDelivery::Typed(outcome));
        }
        ax_attempt = match after_unlanded_ax_write(ax_progress, write_applies_late) {
            UnlandedAxWrite::TypeKeys(attempt) => attempt,
            // Firefox accepts the write but updates AXValue later (#5383).
            UnlandedAxWrite::MayHaveLanded => {
                let return_note = if submit_body.is_some() {
                    "; Return was not sent"
                } else {
                    ""
                };
                return Ok(TypeTextDelivery::Typed(TypeTextOutcome {
                    detail: format!(
                        " via AX write into{idx_str} {role} \"{title}\", which the page \
                         accepted but has not read back yet, so it was not typed again \
                         as keys{return_note}; read the field before retrying"
                    ),
                    path: PATH_AX,
                    verified: false,
                    delivered_chars: None,
                }));
            }
        };
        tracing::debug!(
            "AX write did not land for {role} \"{title}\" (err={err}); \
             falling back to CGEvent keystrokes"
        );
    } else {
        tracing::debug!("No focused element for pid {pid}; using CGEvent keystrokes");
    }

    // The semantic AX rung did not land and this request is restricted to it:
    // the process-scoped CGEvent rung could reach a sibling window, so return
    // the structured refusal instead of escalating.
    if let BackgroundKeyboardPolicy::SemanticOnly(refusal) = keyboard_policy {
        return Ok(TypeTextDelivery::Refused(refusal));
    }

    if let Some(refusal) = synthesis_preflight(
        TextDeliveryRoute::UnicodeSynthesis,
        text.chars().count(),
        delay_ms,
    ) {
        return Ok(TypeTextDelivery::SynthesisRefused {
            path: PATH_KEY_EVENTS,
            refusal,
            ax_attempt,
        });
    }

    // --- Background rung 2: CGEvent keystrokes with read-back. ---
    // Never clear here: a partial AX write is rare, and clearing would violate
    // insert-at-cursor semantics.
    let (verified, delivered_chars) = cgevent_type_verified(
        pid,
        text,
        delay_ms,
        before.as_deref(),
        element_ptr_and_idx,
        /*settle_ms=*/ 0,
        window_id,
        false,
        None,
    )?;
    Ok(TypeTextDelivery::Typed(TypeTextOutcome {
        detail: format!(" via CGEvent ({delay_ms}ms delay)"),
        path: PATH_KEY_EVENTS,
        verified,
        delivered_chars,
    }))
}

fn unconfirmed_ax_write(progress: Option<TypedProgress>, target: &str) -> Option<TypeTextOutcome> {
    let (via, delivered_chars) = match progress? {
        TypedProgress::Partial(delivered) => ("partial AX write", Some(delivered)),
        TypedProgress::Changed => ("AX write", None),
        TypedProgress::Complete | TypedProgress::Unchanged | TypedProgress::Unverifiable => {
            return None
        }
    };
    Some(TypeTextOutcome {
        detail: format!(" via {via} into{target}"),
        path: PATH_AX,
        verified: false,
        delivered_chars,
    })
}

/// The text view an `AXValue` insert writes to.
trait AxTextView {
    fn value(&self) -> Option<String>;
    fn set_value(&self, text: &str) -> crate::ax::bindings::AXError;
}

/// A retained (or borrowed) AX element, released on drop when owned.
struct AxElement {
    element: AXUIElementRef,
    owns: bool,
}

impl AxTextView for AxElement {
    fn value(&self) -> Option<String> {
        unsafe { copy_string_attr(self.element, "AXValue") }
    }

    fn set_value(&self, text: &str) -> crate::ax::bindings::AXError {
        unsafe { set_string_attr(self.element, "AXValue", text) }
    }
}

impl Drop for AxElement {
    fn drop(&mut self) {
        if self.owns {
            unsafe { CFRelease(self.element as _) };
        }
    }
}

/// How background text for kitty goes in.
enum KittyDelivery {
    /// The `AXValue` write was sent, or may have been: never follow it with
    /// keys, which would type the text twice.
    Ax(TypeTextOutcome),
    /// No text view, or AX refused the write before kitty could apply it.
    Keys,
}

/// Background text for kitty: an `AXValue` write on its text view, which
/// kitty commits to the pty as typed text with no key window. Only a write
/// AX refused outright falls back to keys; an error that could follow an
/// applied write (a messaging timeout) reports the text as unverified.
fn kitty_delivery(view: Option<&impl AxTextView>, text: &str) -> KittyDelivery {
    let Some(view) = view else {
        return KittyDelivery::Keys;
    };
    let before = view.value();
    let err = view.set_value(text);
    if ax_value_write_refused(err) {
        return KittyDelivery::Keys;
    }
    // Only a completed write over a readable line can be confirmed: after an
    // indeterminate error, or from a blank line, kitty gaining focus can
    // expose a line that already held the text, so no read-back is awaited.
    let confirmable = err == crate::ax::bindings::kAXErrorSuccess
        && before.as_deref().is_some_and(|before| !before.is_empty());
    let deadline = std::time::Instant::now() + AX_VALUE_ECHO_TIMEOUT;
    let landed = confirmable
        && loop {
            let after = view.value();
            if ax_value_insert_landed(before.as_deref(), after.as_deref(), text) {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(DELIVERY_DRAIN_POLL_INTERVAL);
        };
    KittyDelivery::Ax(TypeTextOutcome {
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
unsafe fn kitty_text_view(
    pid: i32,
    element_ptr_and_idx: Option<(usize, Option<usize>)>,
    window_id: Option<u32>,
) -> Option<AxElement> {
    use crate::ax::bindings::{
        ax_get_window_id, copy_ax_windows_including, copy_children, AXUIElementCreateApplication,
    };

    let owned = |element| AxElement {
        element,
        owns: true,
    };
    if let Some((ptr, _)) = element_ptr_and_idx {
        return Some(AxElement {
            element: ptr as AXUIElementRef,
            owns: false,
        });
    }
    if window_id.is_none() {
        if let Some(element) = focused_element_of_pid(pid) {
            return Some(owned(element));
        }
    }
    let window_id = window_id.or_else(|| app_window_id(pid))?;
    let is_text_area = |element: AXUIElementRef| {
        copy_string_attr(element, "AXRole").as_deref() == Some("AXTextArea")
    };
    if let Some(element) = crate::ax::exact_target::focused_element_in_window(pid, window_id) {
        if is_text_area(element) {
            return Some(owned(element));
        }
        CFRelease(element as _);
    }
    let app = AXUIElementCreateApplication(pid);
    if app.is_null() {
        return None;
    }
    let windows = copy_ax_windows_including(app, pid, window_id);
    CFRelease(app as _);
    let mut found = None;
    for window in windows {
        if found.is_none() && ax_get_window_id(window) == Some(window_id) {
            for child in copy_children(window) {
                if found.is_none() && is_text_area(child) {
                    found = Some(child);
                } else {
                    CFRelease(child as _);
                }
            }
        }
        CFRelease(window as _);
    }
    found.map(owned)
}

/// `pid`'s focused window, else its main window: an app that is not active
/// reports no focused element but still names these windows.
unsafe fn app_window_id(pid: i32) -> Option<u32> {
    use crate::ax::bindings::{ax_get_window_id, copy_element_attr, AXUIElementCreateApplication};

    let app = AXUIElementCreateApplication(pid);
    if app.is_null() {
        return None;
    }
    let window = copy_element_attr(app, "AXFocusedWindow")
        .or_else(|| copy_element_attr(app, "AXMainWindow"));
    CFRelease(app as _);
    let window = window?;
    let window_id = ax_get_window_id(window);
    CFRelease(window as _);
    window_id
}

/// Whether a focused element takes typed text: a text role, or any element
/// that exposes a text selection (custom text views do).
///
/// # Safety
/// `element` must be a live `AXUIElementRef`.
unsafe fn focused_accepts_text(element: AXUIElementRef, role: &str) -> bool {
    is_text_input_role(role)
        || copy_raw_attr(element, SELECTED_RANGE).is_some_and(|range| {
            CFRelease(range);
            true
        })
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
    use crate::ax::bindings::{kAXValueCFRangeType, AXValueGetValue, AXValueRef};
    #[repr(C)]
    struct CfRange {
        location: isize,
        length: isize,
    }
    let value = copy_raw_attr(element, SELECTED_RANGE)?;
    let mut range = CfRange {
        location: -1,
        length: -1,
    };
    let ok = AXValueGetValue(
        value as AXValueRef,
        kAXValueCFRangeType,
        &mut range as *mut CfRange as *mut std::ffi::c_void,
    );
    CFRelease(value);
    if !ok {
        return None;
    }
    Some((
        usize::try_from(range.location).ok()?,
        usize::try_from(range.length).ok()?,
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
    let accepts = canvas_accepts_keys(
        confirmed,
        bundle,
        children
            .iter()
            .map(|&child| copy_string_attr(child, "AXSubrole")),
    );
    for child in children {
        CFRelease(child as _);
    }
    accepts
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
    unsafe {
        match focused_element_of_pid(recipient) {
            Some(element) => {
                let role = copy_string_attr(element, "AXRole").unwrap_or_default();
                let takes = focused_accepts_text(element, &role);
                CFRelease(element as _);
                takes
            }
            None => true,
        }
    }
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
    const CLOCK_STEP: std::time::Duration = std::time::Duration::from_millis(100);
    const GIVE_UP_READS: u32 =
        (super::UNCHANGED_GIVE_UP.as_millis() / CLOCK_STEP.as_millis()) as u32;

    /// A kitty text view whose `AXValue` writes return `err`. It reads
    /// `before` (blank, as an unfocused kitty reads) until written to, then
    /// `after`.
    struct FakeView {
        err: crate::ax::bindings::AXError,
        before: &'static str,
        after: &'static str,
        writes: std::cell::Cell<usize>,
        reads: std::cell::Cell<usize>,
    }

    impl super::AxTextView for FakeView {
        fn value(&self) -> Option<String> {
            self.reads.set(self.reads.get() + 1);
            let written = self.writes.get() > 0;
            Some(if written { self.after } else { self.before }.to_string())
        }

        fn set_value(&self, _: &str) -> crate::ax::bindings::AXError {
            self.writes.set(self.writes.get() + 1);
            self.err
        }
    }

    fn fake(err: crate::ax::bindings::AXError) -> FakeView {
        FakeView {
            err,
            before: "",
            after: "",
            writes: Default::default(),
            reads: Default::default(),
        }
    }

    /// A completed write is verified once kitty's readable line gains the
    /// text. A line that only became readable proves nothing, and after an
    /// indeterminate error no read-back counts: kitty gaining focus can expose
    /// a line that already held the text.
    #[test]
    fn only_a_completed_kitty_write_is_verified_from_its_read_back() {
        use super::{kitty_delivery, KittyDelivery};
        use crate::ax::bindings::{kAXErrorFailure, kAXErrorSuccess};
        const CANNOT_COMPLETE: crate::ax::bindings::AXError = -25204;
        let shown = |err, before| FakeView {
            before,
            after: "❯ git status",
            ..fake(err)
        };
        let view = shown(kAXErrorSuccess, "❯ ");
        let KittyDelivery::Ax(outcome) = kitty_delivery(Some(&view), "git status") else {
            panic!("a completed write fell back to keys");
        };
        assert!(outcome.verified);
        assert_eq!(outcome.delivered_chars, Some(10));
        let view = shown(kAXErrorSuccess, "");
        let KittyDelivery::Ax(outcome) = kitty_delivery(Some(&view), "git status") else {
            panic!("a completed write fell back to keys");
        };
        assert!(!outcome.verified);
        assert_eq!(outcome.delivered_chars, None);
        assert_eq!(view.reads.get(), 1, "a blank line awaits no read-back");
        for err in [CANNOT_COMPLETE, kAXErrorFailure] {
            let view = shown(err, "❯ ");
            let KittyDelivery::Ax(outcome) = kitty_delivery(Some(&view), "git status") else {
                panic!("error {err} fell back to keys");
            };
            assert!(!outcome.verified, "error {err}");
            assert_eq!(outcome.delivered_chars, None, "error {err}");
            assert_eq!(view.reads.get(), 1, "error {err} awaits no read-back");
        }
    }

    /// Keys follow the AXValue write only when AX refused it outright: after
    /// an indeterminate error, or a write kitty took while unfocused, keys
    /// could type the text a second time.
    #[test]
    fn kitty_text_falls_back_to_keys_only_after_a_refused_ax_write() {
        use super::{kitty_delivery, KittyDelivery};
        use crate::ax::bindings::{
            kAXErrorAPIDisabled, kAXErrorAttributeUnsupported, kAXErrorFailure,
            kAXErrorIllegalArgument, kAXErrorInvalidUIElement, kAXErrorSuccess,
        };
        const CANNOT_COMPLETE: crate::ax::bindings::AXError = -25204;
        for err in [kAXErrorSuccess, CANNOT_COMPLETE, kAXErrorFailure] {
            let view = fake(err);
            let KittyDelivery::Ax(outcome) = kitty_delivery(Some(&view), "git status") else {
                panic!("error {err} fell back to keys");
            };
            assert_eq!(view.writes.get(), 1);
            assert!(!outcome.verified);
            assert_eq!(outcome.delivered_chars, None);
        }
        for err in [
            kAXErrorAttributeUnsupported,
            kAXErrorIllegalArgument,
            kAXErrorInvalidUIElement,
            kAXErrorAPIDisabled,
        ] {
            let view = fake(err);
            assert!(matches!(
                kitty_delivery(Some(&view), "git status"),
                KittyDelivery::Keys
            ));
        }
        assert!(matches!(
            kitty_delivery(None::<&FakeView>, "git status"),
            KittyDelivery::Keys
        ));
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
            // Non-frontmost Chromium browsers drop multi-UTF-16-unit batches,
            // so they use one Unicode character per event pair.
            assert_eq!(
                super::unicode_typing_mode(id, false, false),
                super::UnicodeTypingMode::PerCharacter,
                "background {id}"
            );
            // Frontmost Chromium browsers accept batched Unicode payloads (and
            // never emit bare virtual key codes that an active IME would convert).
            assert_eq!(
                super::unicode_typing_mode(id, false, true),
                super::UnicodeTypingMode::BatchedWhenZero,
                "frontmost {id}"
            );
        }
        // Terminals, Electron apps, and every other app keep batched-when-zero
        // regardless of frontmost state.
        for frontmost in [false, true] {
            assert_eq!(
                super::unicode_typing_mode("com.google.Chrome", true, frontmost),
                super::UnicodeTypingMode::BatchedWhenZero
            );
            for id in [
                "com.github.Electron",
                "com.microsoft.VSCode",
                "com.tinyspeck.slackmacgap",
                "com.apple.Safari",
                "com.apple.TextEdit",
                "org.mozilla.firefox",
                "",
            ] {
                assert_eq!(
                    super::unicode_typing_mode(id, false, frontmost),
                    super::UnicodeTypingMode::BatchedWhenZero,
                    "frontmost={frontmost} {id}"
                );
            }
        }
    }

    #[test]
    fn uses_batched_unicode_only_when_mode_and_delay_allow() {
        assert!(super::uses_batched_unicode(
            super::UnicodeTypingMode::BatchedWhenZero,
            0
        ));
        for delay in [1, 20, 30] {
            assert!(!super::uses_batched_unicode(
                super::UnicodeTypingMode::BatchedWhenZero,
                delay
            ));
        }
        for delay in [0, 1, 20, 30] {
            assert!(!super::uses_batched_unicode(
                super::UnicodeTypingMode::PerCharacter,
                delay
            ));
        }
    }

    #[test]
    fn frontmost_resolution_prefers_exact_window_and_fails_safe_when_unknown() {
        assert!(super::is_target_frontmost(Some(true), Some(99), 42));
        assert!(!super::is_target_frontmost(Some(false), Some(42), 42));
        assert!(super::is_target_frontmost(None, Some(42), 42));
        assert!(!super::is_target_frontmost(None, Some(99), 42));
        assert!(!super::is_target_frontmost(None, None, 42));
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
            -1,
            "x",
            None,
            0,
            /*is_terminal_target=*/ true,
            KeyboardRoute {
                delivery_mode: super::super::DeliveryMode::BackgroundPreferred,
                window_id: Some(7),
                keyboard_policy: BackgroundKeyboardPolicy::SemanticOnly(refusal.clone()),
                explicit_target: false,
                key_window_confirmed: false,
                prompt: PromptInput::Refuse,
                under_lock: false,
            },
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
        let result = type_text_in_key_window(
            -1,
            "renamed.txt",
            None,
            0,
            /*is_terminal_target=*/ false,
            KeyboardRoute {
                delivery_mode: super::super::DeliveryMode::BackgroundPreferred,
                window_id: Some(7),
                keyboard_policy: BackgroundKeyboardPolicy::Allowed,
                explicit_target: false,
                key_window_confirmed: false,
                prompt: PromptInput::Refuse,
                under_lock: false,
            },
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
            -1,
            &text,
            None,
            0,
            /*is_terminal_target=*/ true,
            KeyboardRoute {
                delivery_mode: super::super::DeliveryMode::BackgroundPreferred,
                window_id: None,
                keyboard_policy: BackgroundKeyboardPolicy::Allowed,
                explicit_target: false,
                key_window_confirmed: false,
                prompt: PromptInput::Refuse,
                under_lock: false,
            },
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
        assert!(synthesis_preflight(TextDeliveryRoute::UnicodeSynthesis, 6_125, 0).is_none());
        assert!(synthesis_preflight(TextDeliveryRoute::UnicodeSynthesis, 6_126, 0).is_some());
    }

    #[test]
    fn large_atomic_ax_payloads_are_not_subject_to_the_synthesis_budget() {
        assert!(synthesis_preflight(TextDeliveryRoute::AtomicAx, 100_000, 200).is_none());
        assert_eq!(
            typed_progress(None, Some(&"x".repeat(11_500)), &"x".repeat(11_500), None),
            TypedProgress::Complete,
            "a successful one-call AX insertion remains eligible regardless of size"
        );
    }

    #[test]
    fn refusal_diagnostics_distinguish_safe_chunking_from_indeterminate_ax() {
        let refusal = synthesis_preflight(TextDeliveryRoute::UnicodeSynthesis, 6_500, 0)
            .expect("payload must exceed the synthesis budget");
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
        assert_eq!(indeterminate["escalation"]["recommended"], "verify_state");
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
            after_unlanded_ax_write(Some(Unchanged), true),
            UnlandedAxWrite::MayHaveLanded
        );
        assert_eq!(
            after_unlanded_ax_write(Some(Unchanged), false),
            UnlandedAxWrite::TypeKeys(AxAttempt::Unchanged)
        );
        // An unreadable AXValue there is no evidence either: Zen doubled
        // "BONSAI_TOKEN abc123" the same way (#6269).
        assert_eq!(
            after_unlanded_ax_write(Some(Unverifiable), true),
            UnlandedAxWrite::MayHaveLanded
        );
        assert_eq!(
            after_unlanded_ax_write(Some(Unverifiable), false),
            UnlandedAxWrite::TypeKeys(AxAttempt::Unverifiable)
        );
        assert_eq!(
            after_unlanded_ax_write(None, true),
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
    fn typed_progress_classifies_readback() {
        use TypedProgress::*;
        for (before, after, text, expected) in [
            // Catalyst: can't read AXValue back, so delivery cannot be confirmed.
            (None, None, "hi", Unverifiable),
            (Some(""), None, "hi", Unverifiable),
            (None, Some("h"), "hi", Unverifiable),
            (Some(""), Some("hi"), "hi", Complete),
            (Some("ab"), Some("ab hi"), "hi", Complete),
            // An observable prefix is partial delivery, never completion.
            (
                Some(""),
                Some("BEGINpayload"),
                "BEGINpayloadEND",
                Partial(12),
            ),
            (Some("ab"), Some("ab"), "hi", Unchanged),
            (None, None, "", Complete),
            // A submitted field rewrites itself; the shortfall proves nothing.
            (Some("A1"), Some("A1xx"), "$Controls.A1\n", Unverifiable),
            (Some(""), Some("one\ntwo"), "one\ntwo", Complete),
        ] {
            assert_eq!(
                typed_progress(before, after, text, None),
                expected,
                "before={before:?} after={after:?} text={text:?}"
            );
        }
    }

    #[test]
    fn ax_insert_that_leaves_the_value_unchanged_did_not_land() {
        use TypedProgress::*;
        for (before, after, text, selection_was_empty, expected) in [
            // The field already held the piece elsewhere and the write applied
            // nothing (a Chromium contenteditable): not complete.
            (Some("lorem en"), Some("lorem en"), "en", true, Unchanged),
            // A selection replaced by equal text is a legitimate no-op.
            (Some("hi"), Some("hi"), "hi", false, Complete),
            // An insert that landed is still complete.
            (Some("ab en"), Some("ab en en"), "en", true, Complete),
            (Some(""), Some("hi"), "hi", true, Complete),
            // Without a readable before value the substring verdict stands.
            (None, Some("ab en"), "en", true, Complete),
            (Some("ab"), None, "en", true, Unverifiable),
        ] {
            assert_eq!(
                ax_insert_progress(before, after, text, selection_was_empty),
                expected,
                "before={before:?} after={after:?} text={text:?} \
                 selection_was_empty={selection_was_empty}"
            );
        }
    }

    #[test]
    fn delivery_waits_through_a_partial_readback_until_complete() {
        let text = "BEGIN-payload-END";
        let mut values = std::collections::VecDeque::from([
            Some("BEGIN-payload".to_owned()),
            Some(text.to_owned()),
        ]);
        let mut reads = 0;
        let delivery = await_typed_delivery(
            Some(""),
            text,
            false,
            std::time::Instant::now() + std::time::Duration::from_secs(1),
            || {
                reads += 1;
                values.pop_front().flatten()
            },
            || false,
        );
        assert_eq!(delivery, (true, Some(text.chars().count())));
        assert_eq!(reads, 2, "completion must wait past the prefix readback");
    }

    #[test]
    fn drained_prefix_reports_the_delivered_character_count() {
        let delivery = await_typed_delivery(
            Some(""),
            "BEGIN-payload-END",
            false,
            std::time::Instant::now(),
            || Some("BEGIN".to_owned()),
            || false,
        );
        assert_eq!(delivery, (false, Some(5)));
    }

    #[test]
    fn zero_progress_stops_polling_after_the_give_up_window() {
        assert_eq!(
            reads_until_settled(Some("abc"), &["abc"], "xyz"),
            ((false, Some(0)), GIVE_UP_READS)
        );
    }

    #[test]
    fn a_stale_value_after_a_prefix_does_not_end_the_drain_early() {
        let mut values = vec!["a"];
        values.extend(std::iter::repeat_n("", GIVE_UP_READS as usize + 1));
        values.push("abc");
        assert_eq!(
            reads_until_settled(Some(""), &values, "abc"),
            ((true, Some(3)), values.len() as u32)
        );
    }

    #[test]
    fn a_changed_read_back_that_did_not_grow_is_not_a_zero_delivery() {
        let text = "abcdefghijklmnopq";
        assert_eq!(
            typed_progress(Some("xx"), Some("aq"), text, None),
            TypedProgress::Changed
        );
        assert_eq!(
            typed_progress(Some("xxx"), Some("a"), text, None),
            TypedProgress::Changed
        );
        assert_eq!(
            typed_progress(
                Some("say hello world"),
                Some("say \u{201c}hi\u{201d}"),
                "\"hi\"",
                None
            ),
            TypedProgress::Changed
        );
        assert_eq!(
            typed_progress(Some("$ "), Some("$ "), text, None),
            TypedProgress::Unchanged
        );
        assert_eq!(
            typed_progress(Some(""), Some("ab"), text, None),
            TypedProgress::Partial(2)
        );
    }

    #[test]
    fn a_shrinking_read_back_keeps_polling_until_the_text_shows() {
        let mut values = std::collections::VecDeque::from(["h", "hi"]);
        let mut reads = 0;
        let outcome = await_typed_delivery(
            Some("xx"),
            "hi",
            false,
            std::time::Instant::now() + std::time::Duration::from_secs(1),
            || {
                reads += 1;
                values.pop_front().map(str::to_owned)
            },
            || false,
        );
        assert_eq!(outcome, (true, Some(2)));
        assert_eq!(reads, 2);
    }

    #[test]
    fn a_still_changed_read_back_stops_polling_after_the_give_up_window() {
        assert_eq!(
            reads_until_settled(Some("xx"), &["aq"], "abcdefghijklmnopq"),
            ((false, None), GIVE_UP_READS)
        );
    }

    #[test]
    fn a_moving_changed_read_back_keeps_polling_until_the_text_shows() {
        let values = ["d", "dr", "dra", "draf", "draft", "draft ", "final"];
        assert!(values.len() as u32 > GIVE_UP_READS);
        assert_eq!(
            reads_until_settled(Some("draft one"), &values, "final"),
            ((true, Some(5)), values.len() as u32)
        );
    }

    #[test]
    fn an_ax_write_that_changed_the_field_is_not_typed_again() {
        let target = " [3] AXTextField \"Name\"";
        let changed = unconfirmed_ax_write(Some(TypedProgress::Changed), target)
            .expect("a changed field took the write");
        assert_eq!(changed.path, PATH_AX);
        assert!(!changed.verified);
        assert_eq!(changed.delivered_chars, None);
        assert_eq!(
            changed.detail,
            " via AX write into [3] AXTextField \"Name\""
        );
        let partial = unconfirmed_ax_write(Some(TypedProgress::Partial(2)), target)
            .expect("a partial write is reported");
        assert_eq!(partial.delivered_chars, Some(2));
        assert_eq!(
            partial.detail,
            " via partial AX write into [3] AXTextField \"Name\""
        );
        for progress in [
            None,
            Some(TypedProgress::Complete),
            Some(TypedProgress::Unchanged),
            Some(TypedProgress::Unverifiable),
        ] {
            assert!(
                unconfirmed_ax_write(progress, target).is_none(),
                "{progress:?}"
            );
        }
    }

    #[test]
    fn a_native_field_retypes_only_a_proven_partial_tail() {
        assert_eq!(retype_from((false, Some(1)), 5, false, || false), Some(1));
        assert_eq!(retype_from((false, Some(4)), 5, false, || false), Some(4));
        assert_eq!(retype_from((false, Some(4)), 5, false, || true), None);
        assert_eq!(retype_from((false, Some(4)), 5, true, || false), None);
        assert_eq!(retype_from((false, Some(5)), 5, false, || false), None);
        assert_eq!(retype_from((true, Some(5)), 5, false, || false), None);
        assert_eq!(retype_from((false, None), 5, false, || false), None);
        assert_eq!(retype_from((false, Some(0)), 5, false, || false), None);
        assert!(appends_prefix(Some("ab"), Some("ab"), "cde", 0));
        assert!(!appends_prefix(Some("ab"), Some("aX"), "cde", 0));
    }

    #[test]
    fn an_unconfirmed_terminal_insert_reports_no_delivered_count() {
        assert_eq!(reported((false, Some(0)), true), (false, None));
        assert_eq!(reported((false, Some(3)), true), (false, None));
        assert_eq!(reported((true, Some(5)), true), (true, Some(5)));
        assert_eq!(reported((false, Some(3)), false), (false, Some(3)));
        assert_eq!(reported((false, None), false), (false, None));
    }

    #[test]
    fn a_locked_send_to_a_terminal_names_the_terminal_emulator() {
        let terminal = locked_outcome(true, 0);
        assert_eq!(
            terminal.detail,
            " via CGEvent (terminal emulator, 0ms delay)"
        );
        assert_eq!(terminal.path, PATH_KEY_EVENTS);
        assert!(!terminal.verified);
        assert_eq!(terminal.delivered_chars, None);
        assert_eq!(
            locked_outcome(false, 30).detail,
            " via CGEvent (30ms delay)"
        );
    }

    #[test]
    fn a_first_character_per_event_read_back_is_not_retyped() {
        let text = "abcdefghijklmnopq";
        let outcome = await_typed_delivery(
            Some(""),
            text,
            false,
            std::time::Instant::now(),
            || Some("aq".to_owned()),
            || false,
        );
        assert_eq!(outcome, (false, Some(2)));
        assert_eq!(
            retype_from(outcome, text.chars().count(), false, || false),
            Some(2)
        );
        assert!(!appends_prefix(Some(""), Some("aq"), text, 2));
    }

    #[test]
    fn a_partial_is_retyped_only_after_its_typed_prefix() {
        for (before, after, done, appended) in [
            (Some(""), Some("ab"), 2, true),
            (Some("x"), Some("xab"), 2, true),
            (Some("x"), Some("xé"), 1, false),
            (Some("x"), Some("abx"), 2, false),
            (Some(""), Some("ba"), 2, false),
            (Some("x"), Some("yab"), 2, false),
            (Some(""), Some("abc"), 2, false),
            (None, Some("ab"), 2, false),
            (Some(""), None, 2, false),
        ] {
            assert_eq!(
                appends_prefix(before, after, "abcdef", done),
                appended,
                "before={before:?} after={after:?} done={done}"
            );
        }
        assert!(appends_prefix(Some("x"), Some("xé"), "éabc", 1));
    }

    #[test]
    fn a_terminal_screen_is_never_retyped() {
        for (before, after, text) in [
            ("$ read -s pw", "$ read -s pw", "secret"),
            ("one\ntwo\n$ vim", "one\n$ vim", "dd"),
            ("$ ", "$ \nfile-a  file-b", "a long command line"),
        ] {
            let outcome = await_typed_delivery(
                Some(before),
                text,
                true,
                std::time::Instant::now(),
                || Some(after.to_owned()),
                || false,
            );
            assert_eq!(
                retype_from(outcome, text.chars().count(), true, || false),
                None,
                "before={before:?} after={after:?} text={text:?}"
            );
        }
    }

    #[test]
    fn a_terminal_confirms_only_a_copy_its_scrollback_did_not_already_hold() {
        use TypedProgress::*;
        let ran = "$ git push\nok\n$ ";
        for (before, after, terminal, expected) in [
            (ran, "$ git push\nok\n$ git pu", true, Partial(6)),
            ("$ ", "$ git push", true, Complete),
            (ran, "$ git push\nok\n$ git push", true, Complete),
            ("$ git push\nok\n$ clear", "$ git push", true, Changed),
            (ran, ran, true, Unchanged),
            ("git push", "git push", false, Complete),
            (ran, "$ git push\nok\n$ git pu", false, Complete),
        ] {
            assert_eq!(
                typed_progress(
                    Some(before),
                    Some(after),
                    "git push",
                    terminal.then(|| before.matches("git push").count()),
                ),
                expected,
                "before={before:?} after={after:?} terminal={terminal}"
            );
        }
        assert_eq!(
            await_typed_delivery(
                None,
                "git push",
                true,
                std::time::Instant::now(),
                || Some("$ git push".to_owned()),
                || false,
            ),
            (false, None)
        );
        assert_eq!(
            await_typed_delivery(
                Some(ran),
                "git push",
                true,
                std::time::Instant::now(),
                || Some("$ git push\nok\n$ git pu".to_owned()),
                || false,
            ),
            (false, Some(6))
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
    fn ax_backed_web_readbacks_are_downgraded() {
        for path in [PATH_AX, PATH_KEY_EVENTS, PATH_KEY_EVENTS_FG] {
            assert_eq!(
                surface_verification(path, true, true),
                SurfaceVerification {
                    verified: false,
                    untrusted_web_readback: true,
                },
                "path={path}"
            );
        }
    }

    #[test]
    fn web_readback_distrust_preserves_native_and_unverified_outcomes() {
        assert_eq!(
            surface_verification(PATH_KEY_EVENTS_FG, true, false),
            SurfaceVerification {
                verified: true,
                untrusted_web_readback: false,
            },
            "native browser chrome remains eligible for trusted read-back"
        );
        assert_eq!(
            surface_verification(PATH_KEY_EVENTS_FG, false, true),
            SurfaceVerification {
                verified: false,
                untrusted_web_readback: false,
            },
            "an already-unverified delivery is not reclassified as a web echo"
        );
        assert_eq!(
            surface_verification("independent_renderer_oracle", true, true),
            SurfaceVerification {
                verified: true,
                untrusted_web_readback: false,
            },
            "a future independently verified path must not inherit AXValue distrust"
        );
    }

    #[test]
    fn web_readback_escalation_never_recommends_the_completed_pixel_rung() {
        assert_eq!(web_readback_next_rung(true, false), Some("px"));
        assert_eq!(web_readback_next_rung(true, true), None);
        assert_eq!(web_readback_next_rung(false, false), Some("page"));
        assert_eq!(web_readback_next_rung(false, true), Some("page"));
    }

    #[test]
    fn electron_web_ax_background_refuses_before_synthesis() {
        let refusal = electron_background_ax_refusal(
            crate::tools::DeliveryMode::BackgroundPreferred,
            true,
            false,
            true,
        )
        .expect("Electron AX background typing must refuse");
        assert_eq!(refusal.code, "background_unavailable");
        assert_eq!(refusal.advice, Some("px"));

        assert!(electron_background_ax_refusal(
            crate::tools::DeliveryMode::Foreground,
            true,
            false,
            true,
        )
        .is_none());
        assert!(electron_background_ax_refusal(
            crate::tools::DeliveryMode::BackgroundPreferred,
            false,
            true,
            true,
        )
        .is_none());
        assert!(electron_background_ax_refusal(
            crate::tools::DeliveryMode::BackgroundPreferred,
            true,
            false,
            false,
        )
        .is_none());
    }

    #[test]
    fn incomplete_web_ancestry_only_fails_closed_for_electron_background_ax() {
        assert!(electron_background_ax_ancestry_is_unsafe(
            WebAreaClassification::Incomplete
        ));
        assert!(electron_background_ax_ancestry_is_unsafe(
            WebAreaClassification::WindowFocusUnavailable
        ));
        assert!(!electron_background_ax_ancestry_is_unsafe(
            WebAreaClassification::NonWebContent
        ));

        assert!(!web_readback_is_untrusted(
            WebAreaClassification::Incomplete
        ));
        assert!(web_readback_is_untrusted(
            WebAreaClassification::WindowFocusUnavailable
        ));
    }

    #[test]
    fn a_terminal_with_web_read_back_never_gets_web_retype_advice() {
        assert!(!advises_web_rung(true, true));
        assert!(advises_web_rung(true, false));
        assert!(!advises_web_rung(false, false));
        assert!(
            !unconfirmed_advice(PATH_AX, true).1,
            "the terminal note it falls through to must not escalate either"
        );
    }

    #[test]
    fn an_unconfirmed_terminal_insert_is_never_sent_to_the_foreground() {
        for path in [PATH_KEY_EVENTS, PATH_KEY_EVENTS_FG, PATH_AX] {
            let (note, foreground_next) = unconfirmed_advice(path, true);
            assert!(!foreground_next, "path={path}");
            assert!(note.contains("password prompt"), "path={path}");
            assert!(note.contains("do not type the text again"), "path={path}");
            assert!(!note.contains("delivery_mode"), "path={path}");
        }
        let (note, foreground_next) = unconfirmed_advice(PATH_KEY_EVENTS, false);
        assert!(foreground_next);
        assert!(note.contains("re-call with delivery_mode:\"foreground\""));
        assert_eq!(
            unconfirmed_advice(PATH_KEY_EVENTS_FG, false),
            (" — driver could not confirm; verify via screenshot.", false)
        );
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

    fn reads_until_settled(
        before: Option<&str>,
        values: &[&str],
        text: &str,
    ) -> ((bool, Option<usize>), u32) {
        let start = std::time::Instant::now();
        let reads = std::cell::Cell::new(0);
        let outcome = await_typed_delivery_on(
            before,
            text,
            false,
            start + DELIVERY_DRAIN_TIMEOUT,
            || {
                let index = (reads.get() as usize).min(values.len() - 1);
                reads.set(reads.get() + 1);
                Some(values[index].to_owned())
            },
            || false,
            || start + CLOCK_STEP * reads.get(),
        );
        (outcome, reads.get())
    }
}

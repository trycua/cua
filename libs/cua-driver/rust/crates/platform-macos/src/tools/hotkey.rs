// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_contract::HotkeyInput;
use cua_driver_core::desktop_state::spawn_blocking;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_typed_projection,
};
use libc;
use serde_json::Value;
use std::sync::Arc;

use crate::apps;
use crate::focus_guard;
use crate::window_change_detector::WindowChangeDetector;
use cua_driver_core::security_prompt::PromptInput;

use super::ToolState;

pub struct HotkeyTool {
    state: Arc<ToolState>,
}

impl HotkeyTool {
    pub fn new(state: Arc<ToolState>) -> Self {
        Self { state }
    }
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "hotkey".into(),
        description: "Send a shortcut such as [\"cmd\",\"s\"]. Put modifiers (cmd/command, shift, option/alt, \
            ctrl/control, fn) before the key. Background targets the pid without raising the window. \
            An AX token targets the field. Renderers may drop posted keys. Foreground requires \
            window_id, fronts the window and attempts to restore focus.\n\
            \n\
            Background native shortcuts use accessible menu items. Saving through Apple Events \
            requires per-app Automation consent and may show macOS’s first-use consent prompt. The \
            driver verifies scripted saves on disk, and denied permission refuses the save. With \
            --no-automation-prompts, missing consent returns automation_consent_required without \
            keyboard fallback. For a menu item macOS keeps disabled in the background, expect \
            background_unavailable.\n\
            \n\
            Check an unverifiable chord before retrying. Use a pixel click for renderer focus before \
            type_text. For paste, verify clipboard_write with clipboard_read (types and text when \
            applicable) before selecting or replacing content, then send Cmd+V.".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "required": ["keys"],
            "properties": {
                "session": cua_driver_core::tool_schema::session_schema(),
                "pid": { "type": "integer", "description": "Target process ID. Required with x, y; optional with element_token (the token carries the pid)." },
                "keys": {
                    "type": "array",
                    "items": { "type": "string" },
                    "minItems": 2,
                    "description": "Modifier(s) and one non-modifier key, e.g. [\"cmd\", \"c\"]."
                },
                "x": { "type": "number", "description": "Screenshot-pixel X — the element px action form: pixel-click there to focus, then send the combo (so e.g. Cmd+V pastes into that field). Pass with y. Use for Chromium/Electron surfaces the background combo can't reach." },
                "y": { "type": "number", "description": "Screenshot-pixel Y (see x)." },
                "window_id": {
                    "type": "integer",
                    "description": "Target window. Required for delivery_mode:\"foreground\" (the NSMenu activation needs a window). Does NOT itself raise the window — raising is gated on delivery_mode."
                },
                "element_token": cua_driver_core::tool_schema::element_token_schema(),
                "scope": { "type": "string", "enum": ["window", "desktop"], "default": "window", "description": "Use desktop with no pid/window_id to send the chord to the frontmost application." },
                "delivery_mode": cua_driver_core::tool_schema::delivery_mode_schema()
            },
            "additionalProperties": false
        }),
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: true,
    })
}

/// Cmd+V and its paste variants (Cmd+Shift+V, Cmd+Opt+Shift+V).
fn is_paste_combo(modifiers: &[String], key: &str) -> bool {
    key.eq_ignore_ascii_case("v")
        && modifiers.iter().any(|m| {
            matches!(
                m.to_ascii_lowercase().as_str(),
                "cmd" | "command" | "meta" | "super"
            )
        })
}

/// Modifier key names — split the keys array into modifiers + base key.
fn is_modifier(k: &str) -> bool {
    matches!(
        k.to_lowercase().as_str(),
        "cmd"
            | "command"
            | "super"
            | "meta"
            | "win"
            | "shift"
            | "option"
            | "alt"
            | "ctrl"
            | "control"
            | "fn"
    )
}

const HOTKEY_FOCUS_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(200);
const HOTKEY_FOCUS_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);

fn focus_hotkey_element(pid: i32, element_ptr: usize) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + HOTKEY_FOCUS_TIMEOUT;
    loop {
        crate::input::ax_actions::focus_element(element_ptr)?;
        if unsafe {
            super::element_ptr_holds_keyboard_focus_sync(pid, None, element_ptr, false, true)
        } {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            anyhow::bail!("requested hotkey element did not become focused");
        }
        std::thread::sleep(HOTKEY_FOCUS_POLL_INTERVAL);
    }
}

/// Whether `hotkey` should arm reactive focus-steal suppression around its
/// dispatch. Foreground window-addressed chords own their own temporary
/// activation and restoration via `with_foreground_hid_activation*` (matching
/// `click`, `type_text`, and `press_key`).
fn should_suppress_focus(foreground: bool, window_id: Option<u32>) -> bool {
    !(foreground && window_id.is_some())
}

/// Evidence observed right after foreground activation before sending a chord
/// for a resolved web-content `element_token`.
#[derive(Clone, Copy, Debug)]
struct PostActivationWebFocusEvidence {
    prior_outcome: super::PixelFocusOutcome,
    target_focused: bool,
    target_reports_focus: bool,
    target_ax_focus_settable: bool,
    /// `AXFocusedUIElement` is a non-document control inside the page's web area
    /// (for example a hidden `<textarea>` focused by clicking a rich-editor wrapper).
    focused_is_web_control: bool,
}

/// Action to take after foreground activation before sending a web-element chord.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PostActivationWebFocus {
    /// Leave focus as-is and send the chord (preserving any existing selection).
    None,
    /// Activation cleared focus off an element that AX focus previously
    /// confirmed; re-apply `AXFocused` and fail closed if it does not stick.
    RequireAxFocus,
    /// A foreground pixel click ran, yet focus ended up on the web document root,
    /// browser chrome, or nowhere; try `AXFocused` without failing if the
    /// element does not confirm via `AXFocusedUIElement`.
    BestEffortAxFocus,
}

fn decide_post_activation_web_focus(
    evidence: PostActivationWebFocusEvidence,
) -> PostActivationWebFocus {
    if evidence.target_focused || !evidence.target_ax_focus_settable {
        return PostActivationWebFocus::None;
    }
    match evidence.prior_outcome {
        super::PixelFocusOutcome::AlreadyFocused | super::PixelFocusOutcome::FocusedAx => {
            PostActivationWebFocus::RequireAxFocus
        }
        super::PixelFocusOutcome::Clicked => {
            if !evidence.target_reports_focus && !evidence.focused_is_web_control {
                PostActivationWebFocus::BestEffortAxFocus
            } else {
                PostActivationWebFocus::None
            }
        }
    }
}

/// # Safety
///
/// `element_ptr` must be a valid, live `AXUIElementRef` for the duration of the call.
unsafe fn reconfirm_web_hotkey_focus_after_activation(
    pid: i32,
    window_id: u32,
    element_ptr: usize,
    prior_outcome: super::PixelFocusOutcome,
) -> anyhow::Result<()> {
    use core_foundation::base::{CFRelease, CFTypeRef};
    let target = element_ptr as crate::ax::bindings::AXUIElementRef;
    let target_focused = super::element_ptr_holds_keyboard_focus_sync(
        pid,
        Some(window_id),
        element_ptr,
        false,
        true,
    );
    if target_focused {
        return Ok(());
    }
    let target_ax_focus_settable = crate::ax::bindings::is_attribute_settable(target, "AXFocused");
    if !target_ax_focus_settable {
        return Ok(());
    }
    let (target_reports_focus, focused_is_web_control) =
        if prior_outcome == super::PixelFocusOutcome::Clicked {
            let reports = crate::ax::bindings::copy_bool_attr(target, "AXFocused") == Some(true);
            let web_control = if reports {
                false
            } else if let Some(focused) = crate::ax::bindings::focused_element_of_pid(pid) {
                let is_doc = crate::ax::bindings::copy_string_attr(focused, "AXRole")
                    .as_deref()
                    .is_some_and(crate::ax::tree::is_web_content_role);
                let in_web = !is_doc
                    && matches!(
                        super::type_text::classify_target_web_area(
                            pid,
                            Some((focused as usize, None)),
                            Some(window_id),
                        ),
                        super::type_text::WebAreaClassification::WebContent
                    );
                CFRelease(focused as CFTypeRef);
                in_web
            } else {
                false
            };
            (reports, web_control)
        } else {
            (false, false)
        };
    match decide_post_activation_web_focus(PostActivationWebFocusEvidence {
        prior_outcome,
        target_focused,
        target_reports_focus,
        target_ax_focus_settable,
        focused_is_web_control,
    }) {
        PostActivationWebFocus::None => Ok(()),
        PostActivationWebFocus::RequireAxFocus => focus_hotkey_element(pid, element_ptr),
        PostActivationWebFocus::BestEffortAxFocus => {
            let _ = focus_hotkey_element(pid, element_ptr);
            Ok(())
        }
    }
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

#[async_trait]
impl Tool for HotkeyTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        if args.opt_str("scope").as_deref() == Some("desktop")
            && args.get("pid").is_none()
            && args.get("window_id").is_none()
        {
            let input = match parse_typed_projection::<HotkeyInput>("hotkey", &args) {
                Ok(input) => input,
                Err(result) => return result,
            };
            let raw_keys = input.keys;
            if raw_keys.len() < 2 {
                return ToolResult::error("hotkey.keys must contain at least two keys.")
                    .with_structured(serde_json::json!({ "code": "invalid_arguments" }));
            }
            let modifiers: Vec<String> = raw_keys
                .iter()
                .filter(|key| is_modifier(key))
                .cloned()
                .collect();
            let Some(key) = raw_keys.iter().rev().find(|key| !is_modifier(key)).cloned() else {
                return ToolResult::error(
                    "keys must include at least one non-modifier key for desktop hotkey",
                );
            };
            let display = raw_keys.join("+");
            super::cursor_tools::position_desktop_keyboard_cursor(&self.state, &args).await;
            let prompt = PromptInput::from_args(&args);
            let result = spawn_blocking(move || {
                let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                crate::input::keyboard::press_key_global(prompt, &key, &modifier_refs)
            })
            .await;
            return match result {
                Ok(Ok(())) => ToolResult::text(format!("Pressed desktop hotkey {display}."))
                    .with_structured(serde_json::json!({
                        "scope": "desktop",
                        "path": "hid",
                        "effect": "unverifiable"
                    })),
                Ok(Err(error)) => {
                    crate::security_prompt::tool_result(&error).unwrap_or_else(|| {
                        ToolResult::error(format!("desktop hotkey failed: {error}"))
                    })
                }
                Err(error) => ToolResult::error(format!("desktop hotkey task failed: {error}")),
            };
        }

        let pid = match super::target_pid(&self.state, &args) {
            Ok(v) => v,
            Err(e) => return e,
        };

        if args.get("keys").and_then(|v| v.as_array()).is_none() {
            return ToolResult::error("Missing required parameter: keys");
        }
        let raw_keys = args.str_array("keys");

        if raw_keys.is_empty() {
            return ToolResult::error("keys must be a non-empty array of strings.");
        }

        // Split: modifiers are all entries that are modifier names; base key is everything else.
        // Typically: last non-modifier is the key; all others are modifiers.
        let modifiers: Vec<String> = raw_keys
            .iter()
            .filter(|k| is_modifier(k))
            .cloned()
            .collect();
        let non_modifiers: Vec<String> = raw_keys
            .iter()
            .filter(|k| !is_modifier(k))
            .cloned()
            .collect();

        if non_modifiers.is_empty() {
            return ToolResult::error(
                "keys must include at least one non-modifier key (e.g. \"c\" in [\"cmd\", \"c\"]).",
            );
        }

        // Use the last non-modifier key; if there are multiple, treat earlier ones as extra keys.
        let key = non_modifiers.last().unwrap().clone();
        let key_display = raw_keys.join("+");
        let window_id_arg = args.opt_u64("window_id");
        let resolved = match self.state.snapshots.resolve(pid, &args) {
            Ok(resolved) => resolved,
            Err(error) => return error,
        };
        let (element_index, window_id, element_guard) = resolved.into_parts(window_id_arg);
        let window_id = match super::native_window_id(window_id) {
            Ok(window_id) => window_id,
            Err(error) => return error,
        };
        // delivery_mode gates whether we raise: background (default) never fronts
        // the window — passing window_id only targets the combo. foreground is the
        // explicit NSMenu-activation rung for menu shortcuts that ignore a
        // background combo (matches click/type_text).
        let delivery_mode = super::DeliveryMode::parse(args.opt_str("delivery_mode").as_deref());
        let fg = delivery_mode.is_foreground();
        let px = args.get("x").and_then(|value| value.as_f64());
        let py = args.get("y").and_then(|value| value.as_f64());
        if px.is_some() && py.is_some() && element_index.is_some() {
            return ToolResult::error(
                "Pass either element_token (ax) or x,y (px) to hotkey, not both.",
            );
        }

        let element_ptr = element_guard.as_ref().map(|guard| guard.as_ptr());

        let screen_sharing_target = crate::input::keyboard::is_screen_sharing_pid(pid);
        if let Some(error) = screen_sharing_modifier_delivery_error(
            screen_sharing_target,
            !modifiers.is_empty(),
            fg,
            window_id,
        ) {
            return error;
        }

        // ── Menu key equivalents in a background app ──
        // Background key events reach a window's views but never its app's
        // menu key equivalents, so a background cmd+s to TextEdit saved
        // nothing while reporting "Pressed". Such a combo runs its menu item
        // in the background instead (verified for Save), or is refused when
        // macOS keeps the item disabled.
        let mut key_scope: Option<crate::input::skylight::WindowKeyScope> = None;
        if !fg {
            if let Some(wid) = window_id {
                match super::menu_equivalent::try_run_background_menu_equivalent(
                    super::menu_equivalent::BackgroundMenuTarget {
                        state: &self.state,
                        args: &args,
                        pid,
                        window_id: wid,
                        modifiers: &modifiers,
                        key: &key,
                        key_display: key_display.clone(),
                        px,
                        py,
                        element_guard: element_guard.clone(),
                        element_index,
                    },
                    move |ptr| {
                        focus_hotkey_element(pid, ptr).map_err(|_| {
                            ToolResult::error(
                                "hotkey: the requested element did not take focus, so its menu \
                                 command was not run.",
                            )
                        })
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

        // ── Paste must not land in browser chrome ──
        // A background Cmd+V goes to the window's first responder. In a
        // browser that can be the omnibox rather than the page field the
        // caller meant, which pastes (possibly secret) clipboard content into
        // the address bar. With no element/pixel target, refuse when the
        // window's focused field is positively browser chrome.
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
                        "hotkey: the browser's focused field is its own address/search bar, \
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

        // ── Exact-target background gate (macOS background input v1) ──
        // A window-addressed background combo is process-scoped transport: it
        // must prove exact delivery to the requested window (fresh AXWindows
        // membership, not minimized/hidden, no competing same-pid keyboard
        // destination) BEFORE anything is sent — including the px focus
        // click. delivery_mode:"foreground" stays the caller's explicit last
        // resort and is not gated here.
        let _mutation_lease = if !fg {
            if let Some(wid) = window_id {
                match super::gate_background_window_action(
                    pid,
                    wid,
                    element_ptr,
                    super::window_keyboard_action(
                        cua_driver_core::background_input::BackgroundAction::GenericKey,
                    ),
                )
                .await
                {
                    Ok(lease) => Some(lease),
                    Err(refusal_result) => return refusal_result,
                }
            } else {
                None
            }
        } else {
            None
        };

        // Key post: the addressed window must be the confirmed key window.
        if key_scope.is_none() {
            match super::acquire_key_scope(pid, window_id, fg).await {
                Ok(scope) => key_scope = scope,
                Err(refusal) => return refusal,
            }
        }

        // Web-content AX nodes can acknowledge AXFocused without moving the
        // renderer's real first responder. That makes a direct focus write an
        // unsafe oracle for Chromium/WebKit hotkeys: the following PID/HID
        // chord can still land on the renderer's remembered control. Resolve
        // the requested AX node's exact center and reuse the proven PX focus
        // ladder for web areas. The request remains snapshot-bound AX
        // targeting; only the focus transport falls back through a hit-test
        // and, on the explicit foreground rung, a real click when required.
        let web_ax_focus_xy = match window_id {
            Some(wid) => {
                super::menu_equivalent::web_ax_focus_point(
                    pid,
                    wid,
                    element_guard.clone(),
                    element_index,
                )
                .await
            }
            None => None,
        };

        // PX form, plus the web-content AX fallback above: focus the field
        // before sending the combo. When focusing a resolved web-content
        // `element_token`, preserve the retained `AXUIElement` so focus checks
        // and writes target it directly instead of re-hit-testing into
        // Chromium's async hit-test cache (#9747). Foreground delivery still
        // fronts the target for the chord itself and re-confirms element focus
        // after activation.
        let coordinate_focus = {
            let from_zoom = args
                .get("from_zoom")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            match ((px, py), web_ax_focus_xy, element_guard.as_ref()) {
                ((Some(cx), Some(cy)), _, _) => match super::focus_by_pixel(
                    &self.state,
                    pid,
                    window_id,
                    cx,
                    cy,
                    fg,
                    args.opt_str("session"),
                    args.opt_str("_session_id"),
                    from_zoom,
                    false,
                    _mutation_lease.as_ref(),
                )
                .await
                {
                    Ok(true) => Some(super::PixelFocusOutcome::Clicked),
                    Ok(false) => Some(super::PixelFocusOutcome::AlreadyFocused),
                    Err(e) => return e,
                },
                ((None, None), Some((cx, cy)), Some(guard)) => {
                    match super::focus_element_with_pixel_fallback(
                        &self.state,
                        pid,
                        window_id,
                        guard,
                        cx,
                        cy,
                        fg,
                        args.opt_str("session"),
                        args.opt_str("_session_id"),
                        from_zoom,
                        true,
                        _mutation_lease.as_ref(),
                    )
                    .await
                    {
                        Ok(outcome) => Some(outcome),
                        Err(e) => return e,
                    }
                }
                _ => None,
            }
        };

        let _hold_key_scope = &key_scope;

        // A focus click already moved the cursor. Otherwise place a named
        // session's cursor on the element, its remembered position, or the
        // window centre, so a keyboard-first session stays visible.
        let did_pixel_click = (px.is_some() && py.is_some())
            || coordinate_focus == Some(super::PixelFocusOutcome::Clicked);
        if !did_pixel_click {
            let element_center = match element_guard.clone() {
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
        // Background hotkeys like Cmd+N, Cmd+W, Cmd+T can open/close windows or
        // trigger reflex activations; foreground window-addressed chords own
        // their temporary activation and restoration directly via
        // `with_foreground_hid_activation*` (matching click/type_text/press_key).
        let prior_front = apps::frontmost_pid();
        let suppress_focus = should_suppress_focus(fg, window_id);
        let snapshot = if suppress_focus {
            WindowChangeDetector::snapshot(prior_front)
        } else {
            WindowChangeDetector::snapshot_without_suppression(prior_front)
        };
        let prompt = PromptInput::from_args(&args);

        let result = focus_guard::with_focus_suppressed(
            suppress_focus.then_some(pid),
            prior_front,
            "hotkey.CGEvent",
            || async move {
                spawn_blocking(move || {
                    let element_ptr = element_guard.as_ref().map(|guard| guard.as_ptr());
                    let m: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                    match (fg, coordinate_focus, window_id, element_ptr) {
                        // Chrome's native omnibox and Chromium/Electron inputs
                        // require a genuine foreground HID chord. Keep the exact
                        // target frontmost until both key events are consumed;
                        // otherwise Cmd+A/Cmd+V can be silently ignored. When
                        // the caller addressed a web `element_token`, confirm
                        // (and if activation cleared it, re-apply) that element's
                        // focus while the window is active and key (#9747).
                        (true, Some(focus_outcome), Some(wid), element_ptr) => {
                            crate::input::skylight::with_foreground_hid_activation_prepared(
                                pid as libc::pid_t,
                                wid,
                                || {
                                    if let Some(ptr) = element_ptr {
                                        unsafe {
                                            reconfirm_web_hotkey_focus_after_activation(
                                                pid,
                                                wid,
                                                ptr,
                                                focus_outcome,
                                            )
                                        }?;
                                    }
                                    Ok(())
                                },
                                || {
                                    if screen_sharing_target {
                                        crate::input::keyboard::press_key_bare_global(
                                            prompt, pid, &key, &m,
                                        )
                                    } else {
                                        crate::input::keyboard::press_key_global(prompt, &key, &m)
                                    }
                                },
                            )?;
                            Ok(())
                        }
                        // An AX-addressed chord has the same renderer-focus
                        // requirement as the px form. Activate the exact window,
                        // establish and confirm the requested child focus after
                        // activation, then use the guarded global HID queue.
                        (true, None, Some(wid), Some(ptr)) => {
                            crate::input::skylight::with_foreground_hid_activation(
                                pid as libc::pid_t,
                                wid,
                                || {
                                    focus_hotkey_element(pid, ptr)?;
                                    crate::input::keyboard::press_key_bare_global(
                                        prompt, pid, &key, &m,
                                    )
                                },
                            )?;
                            Ok(())
                        }
                        (true, None, Some(wid), None) => {
                            crate::input::skylight::with_foreground_hid_activation(
                                pid as libc::pid_t,
                                wid,
                                || {
                                    crate::input::keyboard::press_key_bare_global(
                                        prompt, pid, &key, &m,
                                    )
                                },
                            )?;
                            Ok(())
                        }
                        // background (default): auth-envelope post to the pid (or the
                        // Open/Save panel service hosting a focused sheet), no raise —
                        // even when window_id was supplied for targeting.
                        (false, None, Some(wid), Some(ptr)) => {
                            focus_hotkey_element(pid, ptr)?;
                            super::press_key::press_background_key(pid, wid, &key, &m)
                        }
                        (false, _, Some(wid), _) => {
                            super::press_key::press_background_key(pid, wid, &key, &m)
                        }
                        (false, None, None, Some(ptr)) => {
                            focus_hotkey_element(pid, ptr)?;
                            crate::input::keyboard::hotkey(pid, &key, &m)
                        }
                        _ => crate::input::keyboard::hotkey(pid, &key, &m),
                    }
                })
                .await
            },
        )
        .await;

        let changes = super::finish_window_observation(snapshot).await;

        match result {
            Ok(Ok(())) => {
                let label = if fg {
                    " (delivery_mode:foreground)"
                } else {
                    ""
                };
                let chromium_embedder = !fg
                    && spawn_blocking(move || super::type_text::is_chromium_embedder(pid))
                        .await
                        .unwrap_or(false);
                let structured = delivered_structured(fg, chromium_embedder);
                let note = if structured.get("escalation").is_some() {
                    format!(" {}", super::CHROMIUM_BACKGROUND_KEY_NOTE)
                } else {
                    String::new()
                };
                ToolResult::text(format!(
                    "Pressed {key_display} on pid {pid}{label}. Read the window before \
                     sending it again.{note}{}",
                    changes.result_suffix()
                ))
                .with_structured(structured)
            }
            Ok(Err(e)) => crate::security_prompt::tool_result(&e)
                .unwrap_or_else(|| ToolResult::error(format!("hotkey failed: {e}"))),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
}

fn delivered_structured(foreground: bool, chromium_embedder: bool) -> Value {
    let mut structured = serde_json::json!({
        "path": if foreground { "key_events_fg" } else { "key_events" },
        "verified": false,
        "effect": "unverifiable",
    });
    if let Some(escalation) =
        super::chromium_background_key_escalation(foreground, chromium_embedder)
    {
        structured["escalation"] = escalation;
    }
    structured
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkey_discloses_background_save_automation_consent() {
        let description = &def().description;
        for phrase in [
            "Apple Events",
            "per-app Automation consent",
            "may show macOS’s first-use consent prompt",
            "denied permission refuses the save",
            "a menu item macOS keeps disabled in the background",
            "automation_consent_required",
        ] {
            assert!(description.contains(phrase), "missing disclosure: {phrase}");
        }
    }

    #[test]
    fn a_delivered_combo_suggests_no_resend() {
        for (foreground, path) in [(false, "key_events"), (true, "key_events_fg")] {
            assert_eq!(
                delivered_structured(foreground, false),
                serde_json::json!({
                    "path": path,
                    "verified": false,
                    "effect": "unverifiable",
                })
            );
        }
    }

    #[test]
    fn a_background_combo_to_a_chromium_app_recommends_foreground() {
        assert_eq!(
            delivered_structured(false, true),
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
    }

    #[test]
    fn a_foreground_combo_to_a_chromium_app_suggests_no_resend() {
        assert_eq!(
            delivered_structured(true, true),
            serde_json::json!({
                "path": "key_events_fg",
                "verified": false,
                "effect": "unverifiable",
            })
        );
    }

    #[tokio::test]
    async fn a_token_only_hotkey_takes_its_pid_from_the_token() {
        let tool = HotkeyTool::new(Arc::new(ToolState::new(false, false, None)));
        let result = tool
            .invoke(serde_json::json!({
                "keys": ["cmd", "c"],
                "element_token": "s7fffffff:0",
            }))
            .await;
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["refusal"]["code"], "stale_element_token");
    }

    #[test]
    fn paste_combo_detection() {
        let m = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(is_paste_combo(&m(&["cmd"]), "v"));
        assert!(is_paste_combo(&m(&["Command", "shift"]), "V"));
        assert!(!is_paste_combo(&m(&["ctrl"]), "v"));
        assert!(!is_paste_combo(&m(&["cmd"]), "c"));
    }

    #[test]
    fn hotkey_contract_accepts_snapshot_bound_ax_targets() {
        let properties = def().input_schema["properties"]
            .as_object()
            .expect("hotkey properties");
        assert!(properties.contains_key("element_token"));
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
    fn foreground_window_hotkeys_do_not_arm_reactive_focus_suppression() {
        assert!(!should_suppress_focus(true, Some(7)));
        assert!(should_suppress_focus(true, None));
        assert!(should_suppress_focus(false, Some(7)));
        assert!(should_suppress_focus(false, None));
    }

    #[test]
    fn post_activation_web_focus_restores_only_when_needed() {
        use super::super::PixelFocusOutcome;

        // Already focused after activation: never touch focus (keeps selection).
        for prior_outcome in [
            PixelFocusOutcome::AlreadyFocused,
            PixelFocusOutcome::FocusedAx,
            PixelFocusOutcome::Clicked,
        ] {
            assert_eq!(
                decide_post_activation_web_focus(PostActivationWebFocusEvidence {
                    prior_outcome,
                    target_focused: true,
                    target_reports_focus: false,
                    target_ax_focus_settable: true,
                    focused_is_web_control: false,
                }),
                PostActivationWebFocus::None
            );
            // Non-focusable element: do not spin on AXFocused.
            assert_eq!(
                decide_post_activation_web_focus(PostActivationWebFocusEvidence {
                    prior_outcome,
                    target_focused: false,
                    target_reports_focus: false,
                    target_ax_focus_settable: false,
                    focused_is_web_control: false,
                }),
                PostActivationWebFocus::None
            );
        }

        // AX focus confirmed before activation, then cleared by activation: fail closed.
        for prior_outcome in [
            PixelFocusOutcome::AlreadyFocused,
            PixelFocusOutcome::FocusedAx,
        ] {
            assert_eq!(
                decide_post_activation_web_focus(PostActivationWebFocusEvidence {
                    prior_outcome,
                    target_focused: false,
                    target_reports_focus: false,
                    target_ax_focus_settable: true,
                    focused_is_web_control: false,
                }),
                PostActivationWebFocus::RequireAxFocus
            );
        }

        // Real click fallback ran: re-apply best-effort if focus fell back to
        // the web document root, browser chrome, or nowhere; leave alone if the
        // target itself reports AXFocused (e.g. WebKit/Tauri) or if the click
        // moved focus onto another web control (e.g. a hidden editor textarea).
        assert_eq!(
            decide_post_activation_web_focus(PostActivationWebFocusEvidence {
                prior_outcome: PixelFocusOutcome::Clicked,
                target_focused: false,
                target_reports_focus: false,
                target_ax_focus_settable: true,
                focused_is_web_control: false,
            }),
            PostActivationWebFocus::BestEffortAxFocus
        );
        assert_eq!(
            decide_post_activation_web_focus(PostActivationWebFocusEvidence {
                prior_outcome: PixelFocusOutcome::Clicked,
                target_focused: false,
                target_reports_focus: true,
                target_ax_focus_settable: true,
                focused_is_web_control: false,
            }),
            PostActivationWebFocus::None
        );
        assert_eq!(
            decide_post_activation_web_focus(PostActivationWebFocusEvidence {
                prior_outcome: PixelFocusOutcome::Clicked,
                target_focused: false,
                target_reports_focus: false,
                target_ax_focus_settable: true,
                focused_is_web_control: true,
            }),
            PostActivationWebFocus::None
        );
    }
}

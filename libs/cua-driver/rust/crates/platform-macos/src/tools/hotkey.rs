// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_contract::HotkeyInput;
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
        description:
            "Press a key combination — e.g. `[\"cmd\", \"c\"]` for Copy, \
             `[\"cmd\", \"shift\", \"4\"]` for screenshot selection. Follows the same \
             `delivery_mode` ladder as click/type_text — it does NOT raise the \
             window by default:\n\
             • `background` (default): post the combo to the target pid WITHOUT \
               fronting or raising it — uses the macOS 14+ auth-message envelope. \
               Chromium/Electron renderers often drop it anyway; an unverifiable \
               result for one carries `escalation.recommended: \"foreground\"`. With an AX target, \
               focus that exact element first. No top-level focus steal. \
               `window_id` here only targets the combo; it does not raise. Background \
               key events never reach a native app's menus, so when the combo is a \
               menu item's key equivalent (cmd+s, cmd+w, ...) and the app is not in \
               front, that menu item runs through accessibility instead (a disabled \
               Save is saved through the app's scripting interface using Apple Events \
               and verified on disk; this requires per-app Automation consent and \
               may show macOS’s first-use consent prompt; denied permission refuses the save); \
               a menu item macOS keeps disabled in the background is refused \
               with `background_unavailable`. With serve --no-automation-prompts, \
               scripting without granted consent refuses with `automation_consent_required`, \
               without keyboard fallback.\n\
             • `foreground`: briefly front the window (NSMenu path, < 1 ms via \
               SLPSSetFrontProcessWithOptions) so native menu key-equivalents \
               (Cmd+Z, Cmd+W) dispatch, then restore the prior frontmost — the \
               explicit escalation for menu-bar shortcuts on non-Chromium apps that \
               ignore a background combo. With an AX target or x,y, the focused field \
               receives the chord through the foreground HID queue (needed by native \
               Chromium fields such as the omnibox). Requires window_id.\n\n\
             A combo is never driver-verifiable (no read-back) → effect:\"unverifiable\"; \
             confirm via screenshot. NOTE: a keyboard combo does NOT focus a text \
             field — to type into a backgrounded Electron input, establish real \
             renderer focus with a PIXEL click first, then `type_text`. If an app only \
             accepts paste, call `clipboard_write`, then `clipboard_read` and verify its \
             types (and text when applicable) before selecting or replacing editor content; \
             only then send Cmd+V.\n\n\
             Recognized modifiers: cmd/command, shift, option/alt, ctrl/control, fn. \
             Non-modifier keys use the same vocabulary as `press_key`. Order: \
             modifiers first, one non-modifier last."
            .into(),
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
        if crate::input::ax_actions::is_element_focused(pid, element_ptr) {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            anyhow::bail!("requested hotkey element did not become focused");
        }
        std::thread::sleep(HOTKEY_FOCUS_POLL_INTERVAL);
    }
}

/// The screenshot-pixel centre of a snapshot element in web content, so the
/// pixel focus click can move the page's focus to it. `None` for an element
/// outside a web area.
async fn web_ax_focus_point(
    pid: i32,
    window_id: u32,
    element: Option<crate::ax::snapshot::RetainedElement>,
    element_index: Option<usize>,
) -> Option<(f64, f64)> {
    let (Some(element), Some(index)) = (element, element_index) else {
        return None;
    };
    let web_element = element.clone();
    let is_web = tokio::task::spawn_blocking(move || {
        super::type_text::target_in_web_area(
            pid,
            Some((web_element.as_ptr(), Some(index))),
            Some(window_id),
        )
    })
    .await
    .unwrap_or(true);
    if !is_web {
        return None;
    }
    tokio::task::spawn_blocking(move || unsafe {
        let (screen_x, screen_y) = crate::ax::bindings::element_screen_center(
            element.as_ptr() as crate::ax::bindings::AXUIElementRef
        )?;
        let frame = super::px_frame::resolve_window_px_frame(window_id).ok()?;
        Some((
            (screen_x - frame.bounds.x) * frame.scale,
            (screen_y - frame.bounds.y) * frame.scale,
        ))
    })
    .await
    .unwrap_or(None)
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
            let result = tokio::task::spawn_blocking(move || {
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
        // nothing while reporting "Pressed". When the combo is a menu item's
        // key equivalent in a native app that is not in front, run that menu
        // item in the background instead (verified for Save), or refuse when
        // macOS keeps it disabled. No key events are sent on this route.
        let mut key_scope: Option<crate::input::skylight::WindowKeyScope> = None;
        if !fg {
            if let (Some(wid), Some(combo)) = (
                window_id,
                super::menu_equivalent::Combo::parse(&modifiers, &key),
            ) {
                let menu_item = tokio::task::spawn_blocking(move || {
                    let native = !super::type_text::is_browser_pid(pid)
                        && !crate::browser::electron_js::ElectronJs::is_electron(pid);
                    let in_front = apps::frontmost_pid() == Some(pid);
                    if native && !in_front {
                        super::menu_equivalent::find(pid, &combo)
                    } else {
                        None
                    }
                })
                .await
                .ok()
                .flatten();
                if let Some(item) = menu_item {
                    // The menu command acts on the app's key window. Make the
                    // addressed window key first, confirmed, or refuse: never
                    // act on another window (CUA-1767).
                    match super::acquire_key_scope(pid, Some(wid), false).await {
                        Ok(scope) => key_scope = scope,
                        Err(refusal) => return refusal,
                    }
                    // The menu command acts on the focused element. A pixel
                    // target, or an element in web content (where AXFocused
                    // can be acknowledged without moving the page's focus),
                    // is focused with the pixel focus click (#5355).
                    let focus_xy = match (px, py) {
                        (Some(x), Some(y)) => Some((x, y)),
                        (None, None) => {
                            web_ax_focus_point(pid, wid, element_guard.clone(), element_index).await
                        }
                        _ => None,
                    };
                    let mut focused = match (element_index, focus_xy) {
                        (Some(index), _) => Some(format!("element [{index}]")),
                        (None, Some((x, y))) => Some(format!("the element at ({x:.0}, {y:.0})")),
                        (None, None) => None,
                    };
                    if let Some((x, y)) = focus_xy {
                        let lease = match super::gate_background_window_action(
                            pid,
                            wid,
                            element_ptr,
                            super::window_keyboard_action(
                                cua_driver_core::background_input::BackgroundAction::GenericKey,
                            ),
                        )
                        .await
                        {
                            Ok(lease) => lease,
                            Err(refusal) => return refusal,
                        };
                        match super::focus_by_pixel(
                            &self.state,
                            pid,
                            Some(wid),
                            x,
                            y,
                            false,
                            args.opt_str("session"),
                            args.opt_str("_session_id"),
                            args.get("from_zoom")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false),
                            Some(&lease),
                        )
                        .await
                        {
                            Ok(true) => {}
                            Ok(false) => focused = None,
                            Err(error) => return error,
                        }
                    } else if let Some(ptr) = element_ptr {
                        let focused =
                            tokio::task::spawn_blocking(move || focus_hotkey_element(pid, ptr))
                                .await;
                        if !matches!(focused, Ok(Ok(()))) {
                            return ToolResult::error(
                                "hotkey: the requested element did not take focus, so its menu \
                                 command was not run.",
                            );
                        }
                    }
                    let menu_result = super::invoke_menu::run_in_background(
                        pid,
                        wid,
                        item.path,
                        super::invoke_menu::MenuRequest::KeyEquivalent(key_display.clone()),
                        false,
                    )
                    .await;
                    // Only LibreOffice's VCL takes a disabled item's shortcut as
                    // keys (#5306); target-safety refusals survive unchanged.
                    let vcl = menu_allows_key_fallback(&menu_result)
                        && tokio::task::spawn_blocking(move || {
                            crate::input::pointer_toolkit::detect(pid)
                                == Some(crate::input::pointer_toolkit::PointerReadingToolkit::Vcl)
                        })
                        .await
                        .unwrap_or(false);
                    if let Some(result) = menu_route_result(menu_result, vcl, focused.as_deref()) {
                        return result;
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
                let chrome = tokio::task::spawn_blocking(move || {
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
                         browser_type for page text.",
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
            Some(wid) => web_ax_focus_point(pid, wid, element_guard.clone(), element_index).await,
            None => None,
        };

        // PX form, plus the web-content AX fallback above: focus the field
        // before sending the combo. Foreground delivery still needs to front
        // the target for the chord itself because the focus helper restores
        // the previous app before returning.
        let coordinate_focus = {
            let focus_xy = match ((px, py), web_ax_focus_xy) {
                ((Some(cx), Some(cy)), _) => Some((cx, cy)),
                ((None, None), Some(center)) => Some(center),
                _ => None,
            };
            if let Some((cx, cy)) = focus_xy {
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
                    fg,
                    args.opt_str("session"),
                    args.opt_str("_session_id"),
                    from_zoom,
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

        let _hold_key_scope = &key_scope;

        // A focus click already moved the cursor. Otherwise place a named
        // session's cursor on the element, its remembered position, or the
        // window centre, so a keyboard-first session stays visible.
        if !coordinate_focus {
            let element_center = match element_guard.clone() {
                Some(guard) => tokio::task::spawn_blocking(move || unsafe {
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
        // Hotkeys like Cmd+N, Cmd+W, Cmd+T explicitly open/close
        // windows. The NSMenu path also briefly activates the target via
        // SLPSSetFrontProcessWithOptions which can race the wildcard
        // suppressor — wrapping ensures both side-effects are observed
        // and the prior frontmost is restored if the activation lingers.
        let prior_front = apps::frontmost_pid();
        let snapshot = WindowChangeDetector::snapshot(prior_front);
        let prompt = PromptInput::from_args(&args);

        let result = focus_guard::with_focus_suppressed(
            Some(pid),
            prior_front,
            "hotkey.CGEvent",
            || async move {
                tokio::task::spawn_blocking(move || {
                    let element_ptr = element_guard.as_ref().map(|guard| guard.as_ptr());
                    let m: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                    match (fg, coordinate_focus, window_id, element_ptr) {
                        // Chrome's native omnibox and Chromium/Electron inputs
                        // require a genuine foreground HID chord. Keep the exact
                        // target frontmost until both key events are consumed;
                        // otherwise Cmd+A/Cmd+V can be silently ignored.
                        (true, true, Some(wid), _) => {
                            crate::input::skylight::with_foreground_hid_activation(
                                pid as libc::pid_t,
                                wid,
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
                        (true, false, Some(wid), Some(ptr)) => {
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
                        (true, false, Some(wid), None) => {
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
                        // background (default): auth-envelope post to the pid, no
                        // raise — even when window_id was supplied for targeting.
                        (false, false, _, Some(ptr)) => {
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
                    && tokio::task::spawn_blocking(move || {
                        super::type_text::is_chromium_embedder(pid)
                    })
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

/// Keys may follow only a plain `background_unavailable`: not while a menu
/// the menu route opened may still be open and would take them.
fn menu_allows_key_fallback(result: &ToolResult) -> bool {
    let data = result.structured_content.as_ref();
    result.is_error == Some(true)
        && data.and_then(|v| v["code"].as_str()) == Some("background_unavailable")
        && data.and_then(|v| v["menu_may_be_open"].as_bool()) != Some(true)
}

/// The result of a background hotkey whose menu route answered `result`, or
/// `None` when the combo goes out as keys.
fn menu_route_result(
    mut result: ToolResult,
    vcl: bool,
    focused: Option<&str>,
) -> Option<ToolResult> {
    let unavailable = menu_allows_key_fallback(&result);
    if unavailable && vcl {
        return None;
    }
    if let Some(focused) = focused.filter(|_| result.is_error == Some(true)) {
        note_focus(&mut result, focused);
    }
    if !unavailable {
        return Some(result);
    }
    if let Some(structured) = result.structured_content.as_mut() {
        structured["escalation"] = serde_json::json!({
            "recommended": "foreground",
            "reason": "macOS keeps this menu item disabled while the app is in the background, \
                       and background key events never reach a native app's menus.",
            "requires": ["window_id"]
        });
    }
    Some(result)
}

fn note_focus(result: &mut ToolResult, focused: &str) {
    let note = format!(" Before the menu command, the call wrote the keyboard focus to {focused}.");
    if let Some(cua_driver_core::protocol::Content::Text { text, .. }) = result.content.first_mut()
    {
        text.push_str(&note);
    }
    if let Some(message) = result
        .structured_content
        .as_mut()
        .and_then(|structured| structured.pointer_mut("/refusal/message"))
    {
        if let Some(text) = message.as_str() {
            *message = format!("{text}{note}").into();
        }
    }
}

/// The result of a background hotkey whose menu route answered `result`, or
/// `None` when the combo goes out as keys.
fn menu_route_result(
    mut result: ToolResult,
    vcl: bool,
    focused: Option<&str>,
) -> Option<ToolResult> {
    let unavailable = menu_allows_key_fallback(&result);
    if unavailable && vcl {
        return None;
    }
    if let Some(focused) = focused.filter(|_| result.is_error == Some(true)) {
        note_focus(&mut result, focused);
    }
    if !unavailable {
        return Some(result);
    }
    if let Some(structured) = result.structured_content.as_mut() {
        structured["escalation"] = serde_json::json!({
            "recommended": "foreground",
            "reason": "macOS keeps this menu item disabled while the app is in the background, \
                       and background key events never reach a native app's menus.",
            "requires": ["window_id"]
        });
    }
    Some(result)
}

fn note_focus(result: &mut ToolResult, focused: &str) {
    let note = format!(" Before the menu command, the call wrote the keyboard focus to {focused}.");
    if let Some(cua_driver_core::protocol::Content::Text { text, .. }) = result.content.first_mut()
    {
        text.push_str(&note);
    }
    if let Some(message) = result
        .structured_content
        .as_mut()
        .and_then(|structured| structured.pointer_mut("/refusal/message"))
    {
        if let Some(text) = message.as_str() {
            *message = format!("{text}{note}").into();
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
    fn menu_safety_refusals_do_not_fall_back_to_keys() {
        for code in [
            "window_not_key",
            "background_unavailable",
            "automation_consent_required",
        ] {
            let result =
                ToolResult::error("refused").with_structured(serde_json::json!({ "code": code }));
            assert_eq!(
                menu_allows_key_fallback(&result),
                code == "background_unavailable"
            );
        }
        assert!(!menu_allows_key_fallback(&ToolResult::error("unknown")));
        assert!(!menu_allows_key_fallback(&ToolResult::text("done")));
        // A menu the route opened may still be open: keys would land in it.
        let open = ToolResult::error("refused").with_structured(serde_json::json!({
            "code": "background_unavailable",
            "menu_may_be_open": true
        }));
        assert!(!menu_allows_key_fallback(&open));
    }

    #[test]
    fn a_disabled_menu_item_is_refused_unless_the_app_takes_its_shortcut_as_keys() {
        let unavailable = || {
            ToolResult::error("disabled").with_structured(serde_json::json!({
                "status": "refused",
                "code": "background_unavailable",
                "effect": "refused",
            }))
        };
        let refused = menu_route_result(unavailable(), false, None).expect("a native app refuses");
        assert_eq!(refused.is_error, Some(true));
        let structured = refused.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], "background_unavailable");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["escalation"]["recommended"], "foreground");
        assert!(
            menu_route_result(unavailable(), true, None).is_none(),
            "LibreOffice takes the shortcut as keys"
        );
        let unbound = ToolResult::error("refused")
            .with_structured(serde_json::json!({ "code": "window_not_key" }));
        assert!(menu_route_result(unbound, true, None).is_some());
        assert!(menu_route_result(ToolResult::text("done"), true, None).is_some());
    }

    #[test]
    fn a_disabled_menu_refusal_names_the_element_the_call_focused() {
        let text = |result: ToolResult| match &result.content[0] {
            cua_driver_core::protocol::Content::Text { text, .. } => text.clone(),
            _ => panic!("a text reply"),
        };
        let unavailable = || {
            ToolResult::error("disabled").with_structured(serde_json::json!({
                "code": "background_unavailable",
                "refusal": { "code": "background_unavailable", "message": "disabled" },
            }))
        };
        let note = " Before the menu command, the call wrote the keyboard focus to element [3].";
        let refused =
            menu_route_result(unavailable(), false, Some("element [3]")).expect("refused");
        let message = refused.structured_content.as_ref().expect("structured")["refusal"]
            ["message"]
            .as_str()
            .expect("message")
            .to_owned();
        let focused = text(refused);
        assert!(focused.ends_with(note), "{focused}");
        assert_eq!(message, focused, "the text and the refusal message match");
        let unfocused = text(menu_route_result(unavailable(), false, None).expect("refused"));
        assert_eq!(unfocused, "disabled");
        let consent = ToolResult::error("no consent").with_structured(serde_json::json!({
            "code": "automation_consent_required",
        }));
        let consent = text(menu_route_result(consent, true, Some("element [3]")).expect("refused"));
        assert!(consent.ends_with(note), "{consent}");
        let done = text(
            menu_route_result(ToolResult::text("done"), true, Some("element [3]")).expect("done"),
        );
        assert_eq!(done, "done");
    }

    #[test]
    fn a_disabled_menu_item_is_refused_unless_the_app_takes_its_shortcut_as_keys() {
        let unavailable = || {
            ToolResult::error("disabled").with_structured(serde_json::json!({
                "status": "refused",
                "code": "background_unavailable",
                "effect": "refused",
            }))
        };
        let refused = menu_route_result(unavailable(), false, None).expect("a native app refuses");
        assert_eq!(refused.is_error, Some(true));
        let structured = refused.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], "background_unavailable");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["escalation"]["recommended"], "foreground");
        assert!(
            menu_route_result(unavailable(), true, None).is_none(),
            "LibreOffice takes the shortcut as keys"
        );
        let unbound = ToolResult::error("refused")
            .with_structured(serde_json::json!({ "code": "window_not_key" }));
        assert!(menu_route_result(unbound, true, None).is_some());
        assert!(menu_route_result(ToolResult::text("done"), true, None).is_some());
    }

    #[test]
    fn a_disabled_menu_refusal_names_the_element_the_call_focused() {
        let text = |result: ToolResult| match &result.content[0] {
            cua_driver_core::protocol::Content::Text { text, .. } => text.clone(),
            _ => panic!("a text reply"),
        };
        let unavailable = || {
            ToolResult::error("disabled").with_structured(serde_json::json!({
                "code": "background_unavailable",
                "refusal": { "code": "background_unavailable", "message": "disabled" },
            }))
        };
        let note = " Before the menu command, the call wrote the keyboard focus to element [3].";
        let refused =
            menu_route_result(unavailable(), false, Some("element [3]")).expect("refused");
        let message = refused.structured_content.as_ref().expect("structured")["refusal"]
            ["message"]
            .as_str()
            .expect("message")
            .to_owned();
        let focused = text(refused);
        assert!(focused.ends_with(note), "{focused}");
        assert_eq!(message, focused, "the text and the refusal message match");
        let unfocused = text(menu_route_result(unavailable(), false, None).expect("refused"));
        assert_eq!(unfocused, "disabled");
        let consent = ToolResult::error("no consent").with_structured(serde_json::json!({
            "code": "automation_consent_required",
        }));
        let consent = text(menu_route_result(consent, true, Some("element [3]")).expect("refused"));
        assert!(consent.ends_with(note), "{consent}");
        let done = text(
            menu_route_result(ToolResult::text("done"), true, Some("element [3]")).expect("done"),
        );
        assert_eq!(done, "done");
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
}

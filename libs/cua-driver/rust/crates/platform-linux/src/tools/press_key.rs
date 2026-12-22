// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_contract::{HotkeyInput, PressKeyInput};
use cua_driver_core::action_record::{ActionTransport, ActualDelivery};
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_typed_projection,
};
use serde_json::{json, Value};
use std::sync::Arc;

use super::impl_::{
    background_key_route, coordinate_frame_is_desktop, coordinate_frame_schema, focus_by_pixel,
    focus_hyprland_foreground, focus_nested_inject_target, foreground_budget,
    foreground_hyprland_key, foreground_hyprland_refusal, inject_terminal_input,
    input_error_result, invalid_pointer_arguments, is_chromium_embedder, is_modifier,
    isolated_hyprland_refusal, key_route_result, keys_refused_for_focused_app_while_action_runs,
    keys_refused_while_action_runs, plugin_action, position_named_session_keyboard_cursor,
    prove_token_element, resolve_cursor_key, resolve_element_local_coords, spawn_blocking_bounded,
    split_key_combo, stale_observed_element, unavailable_chromium_background,
    unavailable_gtk_keyboard_background, unavailable_qt_shortcut_background,
    unavailable_wayland_focused_input_background, unavailable_webkit_keyboard_background,
    wm_chord_background, KeyRoute, ToolState,
};

/// True when `key` names the Enter key in the shared X keysym vocabulary
/// (`key_name_to_keysym`). The terminal pty short-circuit below applies to
/// every spelling of that physical key — `enter`, `return`, any case — so an
/// agent following the documented key names cannot silently lose the keypress
/// on a terminal window (terminals discard synthetic XSendEvent keys).
fn is_enter_key(key: &str) -> bool {
    crate::input::key_name_to_keysym(key).ok() == Some(0xFF0D)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum KeyKind {
    Press,
    Hotkey,
}

pub(super) struct KeyTool {
    pub(super) state: Arc<ToolState>,
    pub(super) kind: KeyKind,
}

static PRESS_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();
static HOTKEY_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[derive(PartialEq, Debug)]
struct Key {
    key: String,
    mods: Vec<String>,
}

impl Key {
    fn chord(self) -> Vec<String> {
        let mut keys = self.mods;
        keys.push(self.key);
        keys
    }
    fn display(&self) -> String {
        self.mods
            .iter()
            .chain([&self.key])
            .cloned()
            .collect::<Vec<_>>()
            .join("+")
    }
    fn from_keys(keys: Vec<String>) -> Result<Self, ToolResult> {
        let (mods, mut ordinary): (Vec<_>, Vec<_>) = keys.into_iter().partition(|k| is_modifier(k));
        if ordinary.len() != 1 || mods.is_empty() || ordinary[0].is_empty() {
            return Err(ToolResult::error(
                "hotkey.keys requires modifiers and exactly one non-modifier key.",
            )
            .with_structured(json!({"code":"invalid_arguments"})));
        }
        Ok(Self {
            key: ordinary.pop().unwrap(),
            mods,
        })
    }
    fn send_native(self) -> anyhow::Result<ActionTransport> {
        if self.mods.is_empty() {
            crate::wayland::press_key_focused(&self.key)
        } else {
            crate::wayland::hotkey_focused(&self.chord())
        }
    }
    fn send_desktop(self) -> anyhow::Result<ActionTransport> {
        if crate::session::is_wayland() {
            return self.send_native();
        }
        let mods = self.mods.iter().map(String::as_str).collect::<Vec<_>>();
        crate::input::send_key_xtest(&self.key, &mods).map(|()| ActionTransport::LinuxXTest)
    }
}

impl KeyKind {
    fn name(self) -> &'static str {
        match self {
            Self::Press => "press_key",
            Self::Hotkey => "hotkey",
        }
    }
    fn desktop(self, args: &Value) -> bool {
        args.get("pid").is_none()
            && (args.get("scope").and_then(Value::as_str) == Some("desktop")
                || self == Self::Press && coordinate_frame_is_desktop(args))
    }
    fn parse(self, args: &Value) -> Result<Key, ToolResult> {
        use cua_driver_core::tool_args::ArgsExt;
        let (key, mut mods) = match self {
            Self::Hotkey if self.desktop(args) => {
                return Key::from_keys(parse_typed_projection::<HotkeyInput>("hotkey", args)?.keys)
            }
            Self::Hotkey if args.get("keys").is_some() => {
                let keys = serde_json::from_value::<Vec<String>>(args["keys"].clone())
                    .map_err(|_| ToolResult::error("hotkey.keys must be a list of key names."))?;
                return Key::from_keys(keys);
            }
            Self::Press if self.desktop(args) => {
                let input = parse_typed_projection::<PressKeyInput>("press_key", args)?;
                (input.key, input.modifiers.unwrap_or_default())
            }
            _ => (args.require_str("key")?, args.str_array("modifiers")),
        };
        let (extra, key) = split_key_combo(&key);
        mods.extend(extra);
        Ok(Key { key, mods })
    }
}
impl KeyTool {
    pub(super) fn validate_args(&self, args: &Value) -> Result<(), ToolResult> {
        use cua_driver_core::tool_args::ArgsExt;
        self.kind.parse(args)?;
        if !self.kind.desktop(args) {
            self.state
                .snapshots
                .resolve(args.u64_or("pid", 0) as i32, args)?;
        }
        Ok(())
    }
}

#[async_trait]
impl Tool for KeyTool {
    fn def(&self) -> &ToolDef {
        if self.kind == KeyKind::Hotkey {
            return HOTKEY_DEF.get_or_init(|| ToolDef {
            name: "hotkey".into(),
            description: "Send a chord such as [\"ctrl\",\"c\"]. X11 background input uses a virtual keyboard. \
                Window-targeted Alt+F4 asks the window manager to close the window and checks for \
                unmapping. Other window manager shortcuts such as Alt+Tab and Super combinations return \
                wm_chord_unavailable in background mode.".into(),
            input_schema: json!({
                "type":"object","required":["keys"],"properties":{
                    "session": cua_driver_core::tool_schema::session_schema(),
                    "pid":{"type":"integer","description":"Target process ID. Omit with scope \"desktop\" to send the chord to the focused application."},
                    "window_id":{"type":"integer","description":"Window id from list_windows. Required with x/y or element_index; optional with element_token (the token carries it)."},
                    "keys":{"type":"array","items":{"type":"string"},"minItems":2,
                        "description":"Modifier(s) + one non-modifier key, e.g. [\"ctrl\",\"c\"]."},
                    "element_token": cua_driver_core::tool_schema::element_token_schema(),
                    "x":{"type":"number","description":"Screenshot-pixel X — the element px action form: pixel-click there to focus, then send the combo (so e.g. Ctrl+V pastes into that field). Pass with y. Use for Chromium/Electron surfaces the background combo can't reach."},
                    "y":{"type":"number","description":"Screenshot-pixel Y (see x)."},
                    "scope":{"type":"string","enum":["window","desktop"],"default":"window","description":"Use \"desktop\" with no pid to send the chord to the focused application. Default \"window\"."},
                    "delivery_mode": crate::input::delivery::delivery_mode_schema()
                },"additionalProperties":false
            }),
            read_only: false, destructive: true, idempotent: false, open_world: true,
        });
        }
        PRESS_DEF.get_or_init(|| ToolDef {
            name: "press_key".into(),
            description: "Press and release a key in the target window.".into(),
            input_schema: json!({
                "type":"object","required":["key"],"properties":{
                    "session": cua_driver_core::tool_schema::session_schema(),
                    "pid":{"type":"integer","description":"Target process ID. Omit with scope \"desktop\" to send the key to the focused application."},
                    "window_id":{"type":"integer","description":"Window id from list_windows. Required with x/y or element_index; optional with element_token (the token carries it)."},
                    "key":{"type":"string","description":"Key name: enter/return, tab, escape, space, backspace, delete, insert, home, end, pageup, pagedown, up, down, left, right, f1-f12, or any single ASCII character."},
                    "modifiers":{"type":"array","items":{"type":"string"},"description":"Modifier keys held while the key is pressed: ctrl, shift, alt, super."},
                    "element_token": cua_driver_core::tool_schema::element_token_schema(),
                    "x":{"type":"number","description":"Pixel X — the element px action form: pixel-click there to focus, then send the key. Use when the key must go to a Chromium/Electron surface the AX path can't focus. Pass with y, no element_token. Window-local pixels by default (same convention as click); for get_desktop_state pixels pass scope:\"desktop\" (or coordinate_frame:\"desktop\")."},
                    "y":{"type":"number","description":"Pixel Y (see x)."},
                    "scope":{"type":"string","enum":["window","desktop"],"default":"window","description":"Use \"desktop\" with no pid to send the key to the focused application. Default \"window\"."},
                    "coordinate_frame": coordinate_frame_schema(),
                    "delivery_mode": crate::input::delivery::delivery_mode_schema()
                },"additionalProperties":false
            }),
            read_only: false, destructive: true, idempotent: false, open_world: true,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        let tool = self.kind.name();
        let stroke = match self.kind.parse(&args) {
            Ok(stroke) => stroke,
            Err(error) => return error,
        };
        let display = stroke.display();
        if self.kind.desktop(&args) {
            if let Some(refusal) = keys_refused_for_focused_app_while_action_runs().await {
                return refusal;
            }
            position_named_session_keyboard_cursor(&self.state, &args, 0, 0, None, None, false)
                .await;
            return match spawn_blocking_bounded(tool, foreground_budget(1), move || {
                stroke.send_desktop()
            })
            .await
            {
                Ok(Ok(sender)) => crate::interaction::sent(
                    tool,
                    &args,
                    sender,
                    ActualDelivery::NotApplicable,
                    format!("Pressed desktop key '{display}'."),
                ),
                Ok(Err(error)) => input_error_result(error),
                Err(error) => ToolResult::error(format!("Task error: {error}")),
            };
        }
        let pid = args.u64_or("pid", 0) as u32;
        let Key { key, mods } = stroke;
        let window_id_arg = args.opt_u64("window_id");
        let resolved = match self.state.snapshots.resolve(pid as i32, &args) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let resolved_element_index = match &resolved {
            cua_driver_core::element_token::ResolvedElement::Element { element_index, .. } => {
                Some(*element_index)
            }
            cua_driver_core::element_token::ResolvedElement::None => None,
        };
        let xid_opt = match &resolved {
            cua_driver_core::element_token::ResolvedElement::Element { window_id, .. } => {
                Some(*window_id)
            }
            cua_driver_core::element_token::ResolvedElement::None => window_id_arg,
        };
        let (pid, xid) = match super::impl_::input_window(pid, xid_opt).await {
            Ok(target) => target,
            Err(refusal) => return refusal,
        };
        if let Some(refusal) = keys_refused_while_action_runs(pid, xid).await {
            return refusal;
        }
        let token = match prove_token_element(pid, &resolved, tool).await {
            Ok(token) => token,
            Err(refusal) => return refusal,
        };

        // ── px form: pixel-click to focus, then the key goes to the focused element ──
        // Reuses click's translation + delivery_mode; after it, deliver via the plain
        // background path (the focus-click already handled fronting when fg). Pass x,y
        // (no element_token) for Chromium/Electron surfaces the AX path can't focus.
        let plan = crate::interaction::Planned::new(
            crate::interaction::Gesture::Key,
            crate::input::delivery::DeliveryMode::from_args(&args),
        )
        .admit();
        let delivery = plan.delivery();
        if plan.isolated() {
            if xid_opt.is_none() {
                return isolated_hyprland_refusal(
                    "an exact window_id is required for isolated keys",
                );
            }
            if resolved_element_index.is_some()
                || args.get("x").is_some()
                || args.get("y").is_some()
            {
                return isolated_hyprland_refusal(
                    "isolated keys address the exact top-level; first click the child explicitly",
                );
            }
            position_named_session_keyboard_cursor(&self.state, &args, pid, xid, None, None, false)
                .await;
            return plugin_action(
                plan,
                &args,
                pid,
                xid,
                crate::wayland::hyprland_input::Action::Key {
                    key,
                    modifiers: mods,
                },
            )
            .await;
        }
        if let Some(refusal) = unavailable_chromium_background(pid, delivery) {
            return refusal;
        }

        if let Some(refusal) = unavailable_webkit_keyboard_background(pid, delivery) {
            return refusal;
        }
        if let Some(refusal) = unavailable_gtk_keyboard_background(pid, delivery) {
            return refusal;
        }
        if let Some(refusal) = unavailable_wayland_focused_input_background(delivery, true) {
            return refusal;
        }
        if !plan.is_native() && delivery.is_background() {
            if let Some(result) = wm_chord_background(pid, xid, &key, &mods).await {
                return if result.is_error == Some(true) {
                    result
                } else {
                    crate::interaction::recorded(
                        result,
                        tool,
                        &args,
                        ActionTransport::LinuxX11Close,
                        ActualDelivery::Background,
                    )
                };
            }
        }
        if let Some(refusal) = unavailable_qt_shortcut_background(pid, xid, &mods, delivery) {
            return refusal;
        }

        let px = args.get("x").and_then(|value| value.as_f64());
        let py = args.get("y").and_then(|value| value.as_f64());
        if px.is_some() != py.is_some() {
            return invalid_pointer_arguments(
                tool,
                "x and y must be passed together (a pixel focus point), or neither",
            );
        }
        if px.is_some() && resolved_element_index.is_some() {
            return ToolResult::error(format!("Pass either element_token or x,y to {tool}."));
        }

        if plan.plugin_foreground() {
            if xid_opt.is_none() {
                return foreground_hyprland_refusal("an exact window_id is required");
            }
            let action = match foreground_hyprland_key(key, mods) {
                Ok(action) => action,
                Err(error) => return error,
            };
            if let Err(error) = focus_hyprland_foreground(
                plan,
                &self.state,
                &args,
                pid,
                xid,
                token.clone(),
                px.zip(py),
            )
            .await
            {
                return error;
            }
            if px.is_none() {
                position_named_session_keyboard_cursor(
                    &self.state,
                    &args,
                    pid,
                    xid,
                    token.clone(),
                    None,
                    false,
                )
                .await;
            }
            return plugin_action(plan, &args, pid, xid, action).await;
        }

        position_named_session_keyboard_cursor(
            &self.state,
            &args,
            pid,
            xid,
            token.clone(),
            px.zip(py),
            false,
        )
        .await;

        // Nested cua-compositor addresses the owning Wayland client directly.
        // Preserve legacy modifiers by promoting the request to a chord.
        if plan.injected() {
            if let Err(error) =
                focus_nested_inject_target(&self.state, &args, pid, xid, token.clone(), px.zip(py))
                    .await
            {
                return error;
            }
            let result = spawn_blocking_bounded(tool, foreground_budget(1), move || {
                if mods.is_empty() {
                    crate::wayland::inject_press_key(pid, xid, &key)
                } else {
                    crate::wayland::inject_hotkey(pid, xid, &Key { key, mods }.chord())
                }
            })
            .await;
            return match result {
                Ok(Ok(())) => crate::interaction::sent(
                    tool,
                    &args,
                    ActionTransport::LinuxCuaCompositorInject,
                    ActualDelivery::Background,
                    format!("Pressed '{display}' via cua-compositor."),
                ),
                Ok(Err(error)) => input_error_result(error),
                Err(error) => ToolResult::error(format!("Task error: {error}")),
            };
        }
        // Chromium needs a pointer focus on the live child before a
        // native chord. Use the same targeting rule for either spelling.
        if plan.is_native()
            && delivery.is_foreground()
            && !mods.is_empty()
            && is_chromium_embedder(pid)
        {
            if let Some(element) = token.clone() {
                let coords = tokio::task::spawn_blocking(move || {
                    resolve_element_local_coords(pid, &element, Some(xid))
                })
                .await;
                let (_, x, y) = match coords {
                    Ok(Ok(point)) => point,
                    Ok(Err(error)) => return input_error_result(error),
                    Err(error) => return ToolResult::error(format!("Task error: {error}")),
                };
                if let Err(error) =
                    focus_by_pixel(&self.state, pid, Some(xid), (x, y), true, &args, false).await
                {
                    return error;
                }
            }
        }
        let px_target = {
            if let (Some(cx), Some(cy)) = (px, py) {
                let from_zoom = args.bool_or("from_zoom", false);
                if let Err(e) = focus_by_pixel(
                    &self.state,
                    pid,
                    Some(xid),
                    (cx, cy),
                    delivery.is_foreground(),
                    &args,
                    from_zoom,
                )
                .await
                {
                    return e;
                }
                Some((cx.round() as i32, cy.round() as i32))
            } else {
                None
            }
        };

        // Native Wayland: send the key to the focused surface.
        // `wayland::press_key` carries no modifier list, so a modified request has
        // to become a chord here — otherwise the modifiers are dropped and the
        // bare key is typed as a character (Ctrl+S inserts a literal "s").
        let cursor_id = resolve_cursor_key(&args);
        let result = spawn_blocking_bounded(
            tool,
            foreground_budget(1),
            move || -> anyhow::Result<KeyRoute> {
                let focus_child = || -> anyhow::Result<()> {
                    if let Some(element) = &token {
                        anyhow::ensure!(
                            crate::atspi::focus_token(pid, element)?,
                            "AT-SPI Component.GrabFocus returned false for element {}",
                            element.index
                        );
                    }
                    Ok(())
                };
                if plan.is_native() {
                    return plan.foreground(pid, xid, || {
                        focus_child()?;
                        Key { key, mods }.send_native().map(KeyRoute::Native)
                    });
                }
                if resolved_element_index.is_none()
                    && mods.is_empty()
                    && is_enter_key(&key)
                    && inject_terminal_input(pid, xid, "\n")?
                {
                    return Ok(KeyRoute::Terminal);
                }
                let m: Vec<_> = mods.iter().map(String::as_str).collect();
                if delivery.is_foreground() {
                    return plan
                        .x11(xid, crate::input::ForegroundOptions::keyboard(), || {
                            focus_child()?;
                            crate::input::send_key_xtest(&key, &m)
                        })
                        .map(|((), report)| KeyRoute::Foreground(report));
                }
                background_key_route(&cursor_id, pid, xid, px_target, &key, &m, token.as_ref())
            },
        )
        .await;
        match result {
            Ok(Ok(route)) => key_route_result(
                tool,
                &args,
                &format!("Pressed '{display}' on pid {pid}"),
                route,
                delivery.is_foreground(),
            ),
            Ok(Err(error)) => resolved_element_index
                .and_then(|idx| stale_observed_element(tool, idx, &error))
                .unwrap_or_else(|| input_error_result(error)),
            Err(error) => ToolResult::error(format!("Task error: {error}")),
        }
    }
}

#[cfg(test)]
mod key_tests {
    use super::*;
    #[test]
    fn aliases_normalize_before_admission_in_both_scopes() {
        for mut target in [
            json!({"pid":123,"window_id":10}),
            json!({"scope":"desktop"}),
        ] {
            let mut hotkey = target.clone();
            hotkey["keys"] = json!(["ctrl", "c"]);
            target["key"] = json!("c");
            target["modifiers"] = json!(["ctrl"]);
            assert_eq!(
                KeyKind::Press.parse(&target).unwrap(),
                KeyKind::Hotkey.parse(&hotkey).unwrap()
            );
            hotkey["keys"] = json!(["ctrl", "c", "v"]);
            assert!(KeyKind::Hotkey.parse(&hotkey).is_err());
            hotkey["keys"] = json!(["ctrl", 3]);
            assert!(KeyKind::Hotkey.parse(&hotkey).is_err());
        }
    }
    #[test]
    fn terminal_enter_accepts_only_enter_keysyms() {
        for name in ["enter", "Enter", "ENTER", "Return", "return", "RETURN"] {
            assert!(is_enter_key(name));
        }
        for name in ["tab", "r", "escape", "ctrl", "enter2"] {
            assert!(!is_enter_key(name));
        }
    }
}

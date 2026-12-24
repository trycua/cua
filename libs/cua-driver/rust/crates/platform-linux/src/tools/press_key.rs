// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::protocol::ToolResult;

use super::impl_::{
    background_key_route, focus_by_pixel, focus_hyprland_foreground, focus_nested_inject_target,
    foreground_budget, foreground_hyprland_action, foreground_hyprland_key,
    foreground_hyprland_refusal, hyprland_foreground, inject_terminal_input, input_error_result,
    isolated_hyprland_action, isolated_hyprland_background, isolated_hyprland_refusal,
    key_route_result, keys_refused_for_focused_app_while_action_runs,
    position_named_session_keyboard_cursor, prove_token_element, resolve_cursor_key,
    spawn_blocking_bounded, split_key_combo, stale_observed_element,
    unavailable_chromium_background, unavailable_gtk_keyboard_background,
    unavailable_qt_shortcut_background, unavailable_wayland_focused_input_background,
    unavailable_webkit_keyboard_background, wm_chord_background, KeyRoute,
};

/// True when `key` names the Enter key in the shared X keysym vocabulary
/// (`key_name_to_keysym`). The terminal pty short-circuit below applies to
/// every spelling of that physical key — `enter`, `return`, any case — so an
/// agent following the documented key names cannot silently lose the keypress
/// on a terminal window (terminals discard synthetic XSendEvent keys).
fn is_enter_key(key: &str) -> bool {
    crate::input::key_name_to_keysym(key).ok() == Some(0xFF0D)
}

/// Turn a modified `press_key` request into the chord an underlying keyboard
/// path expects when it takes a single key and no separate modifier list.
///
/// Returns `None` when there is nothing to promote, so the caller keeps the
/// plain single-key route. Dropping the modifiers instead is not a silent
/// no-op: the bare key still reaches the app and is typed as a character.
fn press_key_chord(mods: &[String], key: &str) -> Option<Vec<String>> {
    if mods.is_empty() {
        return None;
    }
    let mut chord = mods.to_vec();
    chord.push(key.to_owned());
    Some(chord)
}

#[cfg(test)]
#[test]
fn press_key_wayland_foreground_uses_target_foreground_after_background_refusal() {
    use crate::desktop::{Compositor, Desktop};
    use crate::interaction::{foreground_policy, RestoreMode};

    assert_eq!(
        foreground_policy(Desktop::Wayland(Compositor::Other)).key,
        RestoreMode::RestorePrevious
    );
    let source = include_str!("press_key.rs");
    let invoke = source
        .rsplit_once("pub(super) async fn deliver_press_key(")
        .unwrap()
        .1;
    let bg_refusal = invoke
        .find("unavailable_wayland_focused_input_background")
        .expect("press_key must refuse background delivery on native Wayland");
    let wayland_branch = invoke
        .find("if crate::wayland::is_wayland() {")
        .expect("press_key must keep its native Wayland branch");
    assert!(bg_refusal < wayland_branch);
    let tail = &invoke[wayland_branch..];
    let fg_guard = tail
        .find("crate::interaction::with_target_foreground")
        .expect("press_key must activate and verify via with_target_foreground");
    let focused_send = tail
        .find("crate::wayland::press_key_focused")
        .expect("press_key must inject keys only inside the verified foreground transaction");
    assert!(fg_guard < focused_send);
    assert!(tail.contains("crate::interaction::session_policy().key"));
}

impl super::backend::Native {
    pub(super) async fn deliver_press_key(
        &self,
        input: cua_driver_core::os_backend::Input<Self, cua_driver_core::os_backend::Key>,
    ) -> ToolResult {
        let resolved_element_index = input.index();
        let cua_driver_core::os_backend::Input {
            args,
            action,
            desktop,
            pid,
            window_id,
            element: resolved,
            point,
            delivery,
        } = input;
        let cua_driver_core::os_backend::Key { key, modifiers } = action;
        if desktop {
            let display = key.clone();
            if let Some(refusal) = keys_refused_for_focused_app_while_action_runs().await {
                return refusal;
            }
            position_named_session_keyboard_cursor(&self.state, &args, 0, 0, None, None, false)
                .await;
            let wayland = crate::wayland::is_wayland();
            let path = if wayland { "wayland_focused" } else { "xtest" };
            let result =
                spawn_blocking_bounded("desktop press_key", foreground_budget(1), move |req| {
                    if wayland && modifiers.is_empty() {
                        crate::wayland::press_key_focused(req, &key).map(drop)
                    } else if wayland {
                        let mut keys = modifiers;
                        keys.push(key);
                        crate::wayland::hotkey_focused(req, &keys).map(drop)
                    } else {
                        let refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                        crate::input::send_key_xtest(req, &key, &refs)
                    }
                })
                .await;
            return match result {
                Ok(Ok(())) => cua_driver_core::os_backend::desktop_input_result(
                    format!("Pressed desktop key '{display}'."),
                    path,
                ),
                Ok(Err(error)) => ToolResult::error(error.to_string()),
                Err(error) => ToolResult::error(format!("Task error: {error}")),
            };
        }
        let (combo_mods, key) = split_key_combo(&key);
        let mut mods = modifiers;
        mods.extend(combo_mods);
        let xid_opt = window_id;
        let (pid, xid) = match super::impl_::keyboard_window(pid, window_id).await {
            Ok(target) => target,
            Err(refusal) => return refusal,
        };
        let token = match prove_token_element(pid, &resolved, "press_key").await {
            Ok(token) => token,
            Err(refusal) => return refusal,
        };

        // ── px form: pixel-click to focus, then the key goes to the focused element ──
        // Reuses click's translation + delivery_mode; after it, deliver via the plain
        // background path (the focus-click already handled fronting when fg). Pass x,y
        // (no element_token) for Chromium/Electron surfaces the AX path can't focus.

        if isolated_hyprland_background(delivery) {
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
            return isolated_hyprland_action(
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
        if let Some(result) = wm_chord_background(pid, xid, &key, &mods, delivery).await {
            return result;
        }
        if let Some(refusal) = unavailable_qt_shortcut_background(pid, xid, &mods, delivery) {
            return refusal;
        }

        if hyprland_foreground(delivery) {
            if xid_opt.is_none() {
                return foreground_hyprland_refusal("an exact window_id is required");
            }
            let action = match foreground_hyprland_key(key, mods) {
                Ok(action) => action,
                Err(error) => return error,
            };
            if let Err(error) =
                focus_hyprland_foreground(&self.state, &args, pid, xid, token.clone(), point).await
            {
                return error;
            }
            if point.is_none() {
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
            return foreground_hyprland_action(&args, pid, xid, action).await;
        }

        position_named_session_keyboard_cursor(
            &self.state,
            &args,
            pid,
            xid,
            token.clone(),
            point,
            false,
        )
        .await;

        // Nested cua-compositor addresses the owning Wayland client directly.
        // Preserve legacy modifiers by promoting the request to a chord.
        if crate::wayland::is_inject_mode() {
            if let Err(error) =
                focus_nested_inject_target(&self.state, &args, pid, xid, token.clone(), point).await
            {
                return error;
            }
            let result = match press_key_chord(&mods, &key) {
                None => {
                    let key_w = key.clone();
                    cua_driver_core::desktop_state::spawn_blocking(move || {
                        crate::wayland::inject_press_key(
                            crate::input::Request::default(),
                            pid,
                            &key_w,
                        )
                    })
                    .await
                }
                Some(chord) => {
                    cua_driver_core::desktop_state::spawn_blocking(move || {
                        crate::wayland::inject_hotkey(crate::input::Request::default(), pid, &chord)
                    })
                    .await
                }
            };
            return match result {
                Ok(Ok(())) => ToolResult::text(format!(
                    "Pressed key '{key}' (focus-free via cua-compositor)."
                )),
                Ok(Err(e)) => ToolResult::error(e.to_string()),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }

        if let Some(point) = point {
            if let Err(e) = focus_by_pixel(
                &self.state,
                pid,
                Some(xid),
                point,
                delivery.is_foreground(),
                &args,
            )
            .await
            {
                return e;
            }
        }
        let px_target = point.map(|(x, y)| (x.round() as i32, y.round() as i32));

        // Native Wayland: send the key to the focused surface.
        // `wayland::press_key` carries no modifier list, so a modified request has
        // to become a chord here — otherwise the modifiers are dropped and the
        // bare key is typed as a character (Ctrl+S inserts a literal "s").
        if crate::wayland::is_wayland() {
            let key_w = key.clone();
            let chord = press_key_chord(&mods, &key);
            let element = token.clone();
            let result = spawn_blocking_bounded("press_key", foreground_budget(1), move |req| {
                crate::interaction::with_target_foreground(
                    req,
                    pid,
                    xid,
                    crate::interaction::session_policy().key,
                    |req| {
                        if let Some(element) = &element {
                            if !crate::atspi::focus_token(req, pid, element)? {
                                anyhow::bail!(
                                    "AT-SPI Component.GrabFocus returned false for element {}",
                                    element.index
                                );
                            }
                        }
                        match chord {
                            Some(keys) => crate::wayland::hotkey_focused(req, &keys),
                            None => crate::wayland::press_key_focused(req, &key_w),
                        }
                    },
                )
            })
            .await;
            return match result {
                Ok(Ok(route)) => ToolResult::text(format!(
                    "Pressed key '{key}'{}.",
                    crate::wayland::keyboard_route::via(Some(route))
                )),
                Ok(Err(e)) => resolved_element_index
                    .and_then(|idx| stale_observed_element("press_key", idx, &e))
                    .unwrap_or_else(|| ToolResult::error(e.to_string())),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }

        // Foreground: GrabFocus the addressed element before the activation
        // transaction. GTK presents the toplevel on GrabFocus,
        // and that restack inside the transaction would revoke its own proof.
        if let Some(element) = token.as_ref().filter(|_| delivery.is_foreground()).cloned() {
            let element_index = element.index;
            let focused = spawn_blocking_bounded("press_key", foreground_budget(1), move |req| {
                crate::atspi::focus_token(req, pid, &element)
            })
            .await;
            match focused {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => {
                    return ToolResult::error(format!(
                        "AT-SPI Component.GrabFocus returned false for element {element_index}"
                    ))
                }
                Ok(Err(error)) => {
                    return stale_observed_element("press_key", element_index, &error)
                        .unwrap_or_else(|| ToolResult::error(error.to_string()))
                }
                Err(error) => return ToolResult::error(format!("Task error: {error}")),
            }
        }

        let key_for_task = key.clone();
        let cursor_id = resolve_cursor_key(&args);
        // Foreground delivery is one atomic activate-and-XTest transaction.
        // A preceding PX click establishes internal widget focus and gives the
        // prior top-level back; this transaction activates the target again,
        // and the toolkit keeps the widget focus it set.
        let deliver_fg = delivery.is_foreground();
        let result = spawn_blocking_bounded(
            "press_key",
            foreground_budget(1),
            move |req| -> anyhow::Result<KeyRoute> {
                if resolved_element_index.is_none()
                    && mods.is_empty()
                    && is_enter_key(&key_for_task)
                    && inject_terminal_input(pid, xid, "\n")?
                {
                    return Ok(KeyRoute::Terminal);
                }
                let m: Vec<&str> = mods.iter().map(String::as_str).collect();
                // foreground: activate the window first, then inject a REAL key via
                // XTest. Synthetic XSendEvent keys (`send_key`) are dropped by
                // GTK/Qt/Chromium/Firefox, so the foreground rung must use XTest —
                // it delivers to the now-focused window. background = real key
                // events through the XI2 virtual master keyboard (no focus steal),
                // else direct XSendEvent for apps that accept it.
                if deliver_fg {
                    return crate::interaction::with_x11_foreground(
                        req,
                        xid,
                        crate::input::ForegroundOptions::keyboard(),
                        crate::interaction::session_policy().key,
                        |req| crate::input::send_key_xtest(req, &key_for_task, &m),
                    )
                    .map(|((), report)| KeyRoute::Foreground(report));
                }
                background_key_route(
                    req,
                    &cursor_id,
                    cua_driver_core::desktop_state::Window { pid, id: xid },
                    px_target,
                    &key_for_task,
                    &m,
                    token.as_ref(),
                )
            },
        )
        .await;
        let mode_label = if deliver_fg {
            "foreground"
        } else {
            "background"
        };
        match result {
            Ok(Ok(route)) => key_route_result(&format!("Pressed key '{key}'"), route, mode_label),
            Ok(Err(e)) => input_error_result(e),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
}

#[cfg(test)]
mod press_key_tests {
    use super::is_enter_key;

    #[test]
    fn enter_key_gate_accepts_the_documented_enter_spelling() {
        assert!(is_enter_key("enter"));
        assert!(is_enter_key("Enter"));
        assert!(is_enter_key("ENTER"));
    }

    #[test]
    fn enter_key_gate_accepts_the_documented_return_spelling() {
        // `key_name_to_keysym` resolves "return" and "enter" to the same
        // physical key (XK_Return, 0xFF0D); the pty short-circuit must not
        // drop a documented spelling on terminals (they discard synthetic
        // XSendEvent keys, so a dropped short-circuit loses the keypress).
        assert!(is_enter_key("return"));
        assert!(is_enter_key("Return"));
        assert!(is_enter_key("RETURN"));
    }

    #[test]
    fn enter_key_gate_rejects_non_enter_keys() {
        assert!(!is_enter_key("tab"));
        assert!(!is_enter_key("escape"));
        assert!(!is_enter_key("space"));
        assert!(!is_enter_key(""));
    }
}

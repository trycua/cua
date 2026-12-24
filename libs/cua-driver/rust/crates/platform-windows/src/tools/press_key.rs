// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_contract::PressKeyInput;
use cua_driver_core::desktop_state::spawn_blocking;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_typed_projection,
};
use serde_json::{json, Value};
use std::sync::Arc;

use super::impl_::{
    bitmap_to_screen, focus_by_pixel, focus_cached_element_for_foreground,
    position_keyboard_cursor, resolve_onscreen_point_with_scroll, ToolState,
};

/// Background refusal for a XAML shortcut that no UIA element could carry.
/// Posted key messages never reach these targets, so the honest answer is the
/// shared `background_unavailable` signal: the caller retries with
/// `delivery_mode:"foreground"`, which sends the chord through SendInput.
fn xaml_background_unavailable(hwnd: u64, keys: &str, cause: &str) -> ToolResult {
    let text = format!(
        "Background delivery of {keys} is not available on this modern XAML / UWP \
         target (hwnd {hwnd}): {cause}. Posted WM_KEYDOWN/UP is ignored by this \
         target. Retry with delivery_mode:\"foreground\" to send the chord through \
         SendInput, or `click` the matching element from get_window_state."
    );
    cua_driver_core::delivery::background_unavailable_result(
        text,
        "background_unavailable",
        "this XAML target exposes no UIA element for the chord; retry this \
         action with delivery_mode:\"foreground\".",
        json!({
            "target_class": crate::input::delivery::read_class_name(hwnd),
            "event_kind": crate::input::delivery::EventKind::KeyCombo.name(),
            "cause": cause,
            "effect": "refused",
        }),
    )
}

/// Pixel-focused background chords cannot update `GetKeyState` and cannot be
/// safely routed as window-level shortcuts. This does not depend on
/// `has_chromium_descendant`. Unmodified pixel-focused keystrokes still flow to
/// `would_be_silently_dropped` so native and embedded-WebView2 `px/background`
/// key taps continue working.
fn px_focus_drops_background_key(px_focus: bool, has_modifiers: bool) -> bool {
    px_focus && has_modifiers
}

/// Resolve only the admitted control's native message target. UIA SetFocus
/// is not a background preparation step: providers can activate their frame.
fn native_background_key_target(
    element: &crate::uia::snapshot::RetainedElement,
    owner: u64,
    pid: u32,
) -> anyhow::Result<u64> {
    let target = element.native_window_handle().ok_or_else(|| {
        anyhow::anyhow!("background_unavailable: exact element has no native keyboard target")
    })?;
    if !native_target_in_window(target, owner, pid) {
        anyhow::bail!(
            "background_unavailable: exact element's native keyboard target is outside the admitted window"
        );
    }
    Ok(target)
}

/// Whether `target` is the admitted window `owner` or one of its children,
/// owned by `pid`.
pub(super) fn native_target_in_window(target: u64, owner: u64, pid: u32) -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsChild};

    let native = HWND(target as *mut _);
    let mut target_pid = 0;
    let thread = unsafe { GetWindowThreadProcessId(native, Some(&mut target_pid)) };
    thread != 0
        && target_pid == pid
        && (target == owner || unsafe { IsChild(HWND(owner as *mut _), native).as_bool() })
}

/// Whether a background element key belongs to an embedded WebView rather
/// than a native control beside it. `native` is the element's nearest HWND:
/// its own, or a windowless element's nearest windowed ancestor. Only an HWND
/// inside a Chromium window proves WebView content; anything else, including
/// no HWND at all, keeps the exact-HWND route, which refuses what it cannot
/// address instead of focus-clicking a native control.
pub(super) fn element_in_embedded_webview(
    native: Option<u64>,
    owner: u64,
    is_chromium: impl Fn(u64) -> bool,
    parent: impl Fn(u64) -> u64,
) -> bool {
    let Some(mut current) = native else {
        return false;
    };
    for _ in 0..64 {
        if current == 0 {
            return false;
        }
        if is_chromium(current) {
            return true;
        }
        if current == owner {
            return false;
        }
        current = parent(current);
    }
    false
}

pub(super) fn native_parent(hwnd: u64) -> u64 {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GA_PARENT};
    unsafe { GetAncestor(HWND(hwnd as *mut _), GA_PARENT) }.0 as usize as u64
}

fn screen_to_bitmap(hwnd: u64, sx: i32, sy: i32) -> (i32, i32) {
    let (origin_x, origin_y) = bitmap_to_screen(hwnd, 0, 0);
    (sx - origin_x, sy - origin_y)
}

// ── press_key ─────────────────────────────────────────────────────────────────

pub struct PressKeyTool {
    pub(crate) state: Arc<ToolState>,
}
static PRESS_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[async_trait]
impl Tool for PressKeyTool {
    fn def(&self) -> &ToolDef {
        PRESS_DEF.get_or_init(|| ToolDef {
            name: "press_key".into(),
            description: "Press and release one key. Specify window_id when the pid owns multiple windows. \
                Background uses PostMessage or a matching UIA accelerator for XAML shortcuts. Use modifiers for chords.\n\
                \n\
                With element_token, foreground focuses the control first. Background posts to the exact \
                native HWND without establishing focus for later keys. WebView targets may use a focus \
                click. Unsafe background delivery returns background_unavailable.".into(),
            input_schema: json!({
                "type":"object","required":["key"],"properties":{
                    "session": cua_driver_core::tool_schema::session_schema(),
                    "scope":{"type":"string","enum":["window","desktop"],"description":"Use desktop with no pid/window_id to send the key to the current foreground application."},
                    "pid":{"type":"integer","description":"Target process ID."},
                    "key":{"type":"string","description":"Key name (return, tab, escape, up, down, left, right, space, delete, home, end, pageup, pagedown, f1-f12, letter, digit)."},
                    "modifiers":{"type":"array","items":{"type":"string"},"description":"Optional modifier names held while the key is pressed (ctrl/shift/alt/win)."},
                    "element_token": cua_driver_core::tool_schema::element_token_schema(),
                    "x":{"type":"number","description":"Window-local screenshot-pixel X — the element px action form: pixel-click there to focus, then send the key. Use when the key must go to a Chromium/Electron surface the UIA path can't focus. Pass with y, no element_token."},
                    "y":{"type":"number","description":"Window-local screenshot-pixel Y (see x)."},
                    "window_id":{"type":"integer","description":"HWND for the target window. Omit when element_token is supplied; otherwise auto-resolves the pid's first visible window."},
                    "delivery_mode": crate::input::delivery::delivery_mode_schema()
                },"additionalProperties":false
            }),
            read_only: false, destructive: true, idempotent: false, open_world: true,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use crate::input::delivery::{DeliveryMode, EventKind};
        use cua_driver_core::tool_args::ArgsExt;
        if args.get("scope").and_then(Value::as_str) == Some("desktop")
            && args.get("pid").is_none()
            && args.get("window_id").is_none()
        {
            let input = match parse_typed_projection::<PressKeyInput>("press_key", &args) {
                Ok(input) => input,
                Err(result) => return result,
            };
            let key = input.key;
            let mods = input.modifiers.unwrap_or_default();
            let hwnd = match crate::input::mouse::foreground_window() {
                Ok(hwnd) => hwnd,
                Err(error) => return ToolResult::error(error.to_string()),
            };
            position_keyboard_cursor(&self.state, &args, hwnd, None).await;
            let key_display = key.clone();
            return match spawn_blocking(move || {
                let modifiers: Vec<&str> = mods.iter().map(String::as_str).collect();
                crate::input::send_key_synthesized(hwnd, &key, &modifiers)
            })
            .await
            {
                Ok(Ok(())) => ToolResult::text(format!(
                    "Sent {key_display} to the foreground application (scope:desktop)."
                ))
                .with_structured(json!({
                    "scope": "desktop", "path": "SendInput", "key": key_display,
                    "effect": "unverifiable"
                })),
                Ok(Err(error)) => crate::typing_turn::foreground_input_error(error),
                Err(error) => ToolResult::error(format!("desktop key task failed: {error}")),
            };
        }
        let key = match args.require_str("key") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let mods: Vec<String> = args.str_array("modifiers");
        let raw_pid = match args.require_i64("pid") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let pid = raw_pid as u32;
        let resolved = match self.state.snapshots.resolve(pid as i32, &args) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let (elem_idx, hwnd_opt, admitted) = resolved.into_parts(args.opt_u64("window_id"));
        let delivery = DeliveryMode::from_args(&args);
        // Swift requires window_id when element_index is supplied — ports the
        // same validation.

        // px form: pixel-click to focus, then the key goes to the focused element.
        // Reuses click's translation + delivery_mode; after it, deliver via the
        // plain background post path (the focus-click already handled fronting if
        // foreground), so skip the background_unavailable check + foreground swap
        // below. Mirrors macOS press_key.
        let px_focus = {
            let px = args.get("x").and_then(|v| v.as_f64());
            let py = args.get("y").and_then(|v| v.as_f64());
            if let (Some(cx), Some(cy)) = (px, py) {
                if elem_idx.is_some() {
                    return ToolResult::error(
                        "Pass either element_token (ax) or x,y (px) to press_key, not both.",
                    );
                }

                if let Err(e) = focus_by_pixel(
                    &self.state,
                    pid,
                    hwnd_opt,
                    cx,
                    cy,
                    delivery.is_foreground(),
                    args.opt_str("session"),
                    args.opt_str("_session_id"),
                    false,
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

        let hwnd = match hwnd_opt {
            Some(h) => h,
            None => {
                let windows = spawn_blocking({
                    let admitted = admitted.clone();
                    move || {
                        let _admission = &admitted;
                        crate::win32::list_windows(Some(pid))
                    }
                })
                .await
                .unwrap_or_default();
                match windows.first() {
                    Some(w) => w.hwnd,
                    None => {
                        return ToolResult::error(format!(
                            "No windows found for pid {pid}. Provide window_id."
                        ))
                    }
                }
            }
        };

        // Classify known background drops before touching UIA focus. Focusing
        // first made an honest Chromium refusal transiently activate the target.
        let has_modifiers = !mods.is_empty();
        // A posted chord cannot reach XAML controls. Use an advertised
        // accelerator only for background window shortcuts.
        if has_modifiers
            && delivery.is_background()
            && !px_focus
            && elem_idx.is_none()
            && crate::input::is_xaml_host_hwnd(hwnd)
        {
            let mut accelerator_keys = mods.clone();
            accelerator_keys.push(key.clone());
            let accelerator_combo = accelerator_keys.join("+");
            let key_display_for_result = accelerator_combo.clone();
            // `try_invoke_accelerator_in_window` bounds the cross-process
            // subtree walk, so a hung provider ends in the refusal below
            // instead of blocking the daemon.
            let result = spawn_blocking({
                let admitted = admitted.clone();
                move || {
                    let _admission = &admitted;
                    crate::uia::windows_enum::try_invoke_accelerator_in_window(
                        hwnd as isize,
                        &accelerator_combo,
                    )
                }
            })
            .await;
            return match result {
                Ok(Ok((true, _))) => ToolResult::text(format!(
                    "✅ Pressed {key_display_for_result} on pid {raw_pid} via UIA \
                     InvokePattern/TogglePattern (XAML / UWP target)."
                )),
                Ok(Ok((false, scanned))) => xaml_background_unavailable(
                    hwnd,
                    &key_display_for_result,
                    &format!(
                        "no UIA AcceleratorKey or `(Ctrl+X)`-style name hint matches \
                         `{key_display_for_result}` (scanned {scanned} element(s)); the \
                         action may sit behind a closed menu"
                    ),
                ),
                Ok(Err(e)) => xaml_background_unavailable(
                    hwnd,
                    &key_display_for_result,
                    &format!("the UIA accelerator route failed: {e}"),
                ),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }
        let event_kind = if has_modifiers {
            EventKind::KeyCombo
        } else {
            EventKind::Keystroke
        };
        if delivery.is_background()
            && (px_focus_drops_background_key(px_focus, has_modifiers)
                || crate::input::delivery::background_key_would_be_dropped(
                    hwnd,
                    event_kind,
                    has_modifiers && elem_idx.is_some(),
                    &admitted,
                )
                .await)
        {
            // A menu command applies to the entire window. Never substitute
            // it for input aimed at a control or a guessed window of the PID.
            if has_modifiers
                && elem_idx.is_none()
                && args.get("x").is_none()
                && args.get("y").is_none()
                && matches!(
                    args.get("scope").and_then(Value::as_str),
                    None | Some("window")
                )
                && args.opt_u64("window_id") == Some(hwnd)
                && raw_pid == i64::from(pid)
            {
                let mut full_keys = mods;
                full_keys.push(key);
                let key_display = full_keys.join("+");
                let posted = spawn_blocking(move || {
                    crate::input::menu_shortcut::try_post(pid, hwnd, &full_keys)
                })
                .await;
                match posted {
                    Ok(Some(())) => {
                        return ToolResult::text(format!(
                            "Posted the menu command for {key_display} to window {hwnd}. \
                             Verify its effect from fresh state."
                        ))
                        .with_structured(json!({"path": "PostMessage", "effect": "unverifiable"}));
                    }
                    Ok(None) => {}
                    Err(e) => return ToolResult::error(format!("Task error: {e}")),
                }
            }
            return crate::input::delivery::background_unavailable_error(hwnd, event_kind);
        }

        // The px form's focus click already moved the cursor. Otherwise place
        // a named session's cursor so a keyboard-first session stays visible.
        if !px_focus {
            let element_center = admitted
                .as_ref()
                .map(|element| (element.center.0 as f64, element.center.1 as f64));
            position_keyboard_cursor(&self.state, &args, hwnd, element_center).await;
        }

        // Embedded WebView keys need the renderer's actual focus target,
        // not merely the owning top-level HWND. These hosts
        // can activate their frame from UIA SetFocus even under
        // WS_EX_NOACTIVATE. Their proven-safe pixel route establishes renderer
        // focus with a posted click, so reuse that route at the AX element's
        // cached center.
        let background_webview_focus = elem_idx.is_some()
            && delivery.is_background()
            && crate::input::has_chromium_descendant(hwnd)
            && spawn_blocking({
                let admitted = admitted.clone();
                move || {
                    let native = admitted
                        .as_ref()
                        .and_then(|element| element.nearest_native_window_handle());
                    element_in_embedded_webview(
                        native,
                        hwnd,
                        crate::input::is_chromium_target_window,
                        native_parent,
                    )
                }
            })
            .await
            .unwrap_or(false);
        // Native controls are addressed directly below; only the existing
        // WebView focus-click route needs an activation guard.
        let mut noact =
            match super::impl_::background_guard(Some(hwnd), background_webview_focus).await {
                Ok(guard) => guard,
                Err(refusal) => return refusal,
            };
        if let Some(idx) = elem_idx.filter(|_| background_webview_focus) {
            let Some((cx, cy)) = admitted.as_ref().map(|element| element.center) else {
                return ToolResult::error(format!(
                    "Element {idx} not in cache for hwnd={hwnd}. Call get_window_state first."
                ));
            };
            let (cx, cy) = match resolve_onscreen_point_with_scroll(
                &admitted,
                hwnd,
                idx,
                cx,
                cy,
                "focusing for key delivery",
            ) {
                Ok(point) => point,
                Err(result) => return result,
            };
            let (px, py) = screen_to_bitmap(hwnd, cx, cy);
            // Release the outer guard before the shared pixel helper. ClickTool
            // owns a guard around the click itself, then releases it before its
            // renderer settle period. This is the exact route already proven by
            // the PX background cell, including targeted injection fallback.
            drop(noact.take());
            if let Err(error) = focus_by_pixel(
                &self.state,
                pid,
                Some(hwnd),
                px as f64,
                py as f64,
                false,
                args.opt_str("session"),
                args.opt_str("_session_id"),
                true,
            )
            .await
            {
                return error;
            }
        }
        let key_display = key.clone();
        // Foreground: send_key_synthesized takes the SetForegroundWindow path.
        // Skipped when px-focus already fronted/clicked the target — the key then
        // goes via the plain background post path below.
        if !px_focus && delivery == DeliveryMode::Foreground {
            let focus_target = elem_idx.map(|idx| {
                let point = admitted.as_ref().map(|element| element.center);
                (idx, point)
            });
            let send_result = spawn_blocking({
                let admitted = admitted.clone();
                move || {
                    let _admission = &admitted;
                    let m: Vec<&str> = mods.iter().map(String::as_str).collect();
                    crate::input::send_key_synthesized_after_focus(hwnd, &key, &m, || {
                        if let Some((idx, point)) = focus_target {
                            focus_cached_element_for_foreground(&admitted, hwnd, idx, point)?;
                        }
                        Ok(())
                    })
                }
            })
            .await;
            return match send_result {
                Ok(Ok(())) => ToolResult::text(format!(
                    "✅ Sent {key_display} via SendInput on pid {raw_pid} (delivery_mode:foreground)."
                )),
                Ok(Err(e)) => crate::typing_turn::foreground_input_error(e),
                Err(e)     => ToolResult::error(format!("Task error: {e}")),
            };
        }
        if elem_idx.is_none() && !px_focus {
            if let Some(refusal) =
                super::impl_::refuse_if_window_unanswered(hwnd, "press_key").await
            {
                return refusal;
            }
        }
        let result = spawn_blocking({
            let admitted = admitted.clone();
            move || {
                let _admission = &admitted;
                let m: Vec<&str> = mods.iter().map(String::as_str).collect();
                if elem_idx.is_some() && delivery.is_background() && !background_webview_focus {
                    let element = admitted.as_ref().ok_or_else(|| {
                        anyhow::anyhow!("background_unavailable: missing admitted keyboard element")
                    })?;
                    let target = native_background_key_target(element, hwnd, pid)?;
                    crate::input::keyboard::post_key_to_hwnd(target, &key, &m)
                } else {
                    crate::input::post_key(hwnd, &key, &m)
                }
            }
        })
        .await;
        match result {
            Ok(Ok(())) => ToolResult::text(format!(
                "📨 Sent {key_display} to pid {raw_pid} via PostMessage (not verified). \
                 If it didn't land, retry with delivery_mode:\"foreground\"."
            ))
            .with_structured(serde_json::json!({
                "path": "key_events",
                "key": key_display,
                "verified": false,
                "verify": "unreadable",
                "effect": "unverifiable",
                "escalation": {
                    "recommended": "foreground",
                    "reason": "background key delivery could not be confirmed — re-call \
                               with delivery_mode:\"foreground\" if a screenshot shows the key didn't land."
                },
            })),
            Ok(Err(e)) if e.to_string().starts_with("background_unavailable:") => {
                cua_driver_core::delivery::background_unavailable_result(
                    format!("{e}; no keyboard input was sent"),
                    "background_unavailable",
                    "exact-control background keyboard delivery is unavailable; retry with delivery_mode:\"foreground\"",
                    json!({"window_id": hwnd, "event_kind": event_kind.name()}),
                )
            }
            Ok(Err(e)) => ToolResult::error(e.to_string()),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{element_in_embedded_webview, px_focus_drops_background_key};

    const OWNER: u64 = 0x100;
    const EDIT: u64 = 0x200;
    const WEBVIEW_HOST: u64 = 0x300;
    const RENDERER: u64 = 0x400;

    fn is_chromium(hwnd: u64) -> bool {
        hwnd == WEBVIEW_HOST
    }

    fn parent(hwnd: u64) -> u64 {
        match hwnd {
            EDIT | WEBVIEW_HOST => OWNER,
            RENDERER => WEBVIEW_HOST,
            _ => 0,
        }
    }

    #[test]
    fn native_control_beside_a_webview_keeps_its_exact_hwnd() {
        assert!(!element_in_embedded_webview(
            Some(EDIT),
            OWNER,
            is_chromium,
            parent
        ));
        // A windowless native control's nearest HWND is the owner itself.
        assert!(!element_in_embedded_webview(
            Some(OWNER),
            OWNER,
            is_chromium,
            parent
        ));
    }

    #[test]
    fn element_without_a_windowed_ancestor_is_not_webview_content() {
        assert!(!element_in_embedded_webview(
            None,
            OWNER,
            is_chromium,
            parent
        ));
    }

    #[test]
    fn webview_elements_take_the_focus_click_route() {
        assert!(element_in_embedded_webview(
            Some(OWNER),
            OWNER,
            |hwnd| hwnd == OWNER,
            parent
        ));
        assert!(element_in_embedded_webview(
            Some(WEBVIEW_HOST),
            OWNER,
            is_chromium,
            parent
        ));
        assert!(element_in_embedded_webview(
            Some(RENDERER),
            OWNER,
            is_chromium,
            parent
        ));
    }

    #[test]
    fn xaml_background_miss_is_a_background_unavailable_refusal() {
        let result = super::xaml_background_unavailable(0, "ctrl+s", "no element matches");
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], "background_unavailable");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["event_kind"], "key_combo");
        assert_eq!(structured["escalation"]["recommended"], "foreground");
        assert_eq!(structured["cause"], "no element matches");
    }

    #[test]
    fn px_focus_refuses_background_chords_without_blocking_plain_keys() {
        assert!(!px_focus_drops_background_key(false, false));
        assert!(!px_focus_drops_background_key(false, true));
        assert!(!px_focus_drops_background_key(true, false));
        assert!(px_focus_drops_background_key(true, true));
    }
}

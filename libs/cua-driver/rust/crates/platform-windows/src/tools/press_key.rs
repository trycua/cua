// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::foreground_error::foreground_input_error;
use cua_driver_core::desktop_state::spawn_blocking;
use cua_driver_core::protocol::ToolResult;
use serde_json::json;

use super::impl_::{
    bitmap_to_screen, focus_cached_element_for_foreground, position_keyboard_cursor,
    resolve_onscreen_point_with_scroll,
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

/// Explicit UIPI refusal when a background XAML accelerator cannot walk or
/// reach a higher-integrity target. Unlike [`xaml_background_unavailable`],
/// this omits the `foreground` escalation because UIPI blocks `SendInput` too.
fn xaml_uipi_blocked(hwnd: u64, refusal: String) -> ToolResult {
    ToolResult::error(refusal).with_structured(json!({
        "code": "background_uipi_blocked",
        "effect": "refused",
        "window_id": hwnd,
        "event_kind": crate::input::delivery::EventKind::KeyCombo.name(),
    }))
}

/// Pixel-focused background chords cannot update `GetKeyState` and cannot be
/// safely routed as window-level shortcuts. This does not depend on
/// `has_chromium_descendant`. Unmodified pixel-focused keystrokes still flow to
/// `would_be_silently_dropped` so native and embedded-WebView2 `px/background`
/// key taps continue working.
fn px_focus_drops_background_key(px_focus: bool, has_modifiers: bool) -> bool {
    px_focus && has_modifiers
}

fn is_select_step(key: &str, has_modifiers: bool, pixel: bool) -> bool {
    !pixel && !has_modifiers && matches!(key, "up" | "down")
}

#[test]
fn only_plain_vertical_arrows_can_step_a_focused_combo() {
    for key in ["up", "down"] {
        assert!(is_select_step(key, false, false));
        assert!(!is_select_step(key, true, false));
        assert!(!is_select_step(key, false, true));
    }
    for key in ["left", "right", "enter", "escape", "a"] {
        assert!(!is_select_step(key, false, false));
    }
}

/// Explicit foreground key delivery always uses `SendInput`, even after a pixel
/// focus click and regardless of `DesktopMode`. `PostMessageW` does not update
/// Win32 `GetKeyState`, so Electron and Tauri/WebView2 drop modifier state
/// (such as `Ctrl+Shift`) on foreground pixel-focused chords even though the
/// renderer control is focused.
fn uses_send_input(delivery: crate::input::delivery::DeliveryMode, _px_focus: bool) -> bool {
    delivery == crate::input::delivery::DeliveryMode::Foreground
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
        let delivery = call.delivery;
        let cua_driver_core::os_backend::Key { key, modifiers, .. } = action;
        use crate::input::delivery::EventKind;
        if desktop {
            let mods = modifiers;
            let hwnd = match crate::input::mouse::foreground_window() {
                Ok(hwnd) => hwnd,
                Err(error) => return ToolResult::error(error.to_string()),
            };
            position_keyboard_cursor(&self.state, &call, hwnd, None).await;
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
                Ok(Err(error)) => foreground_input_error(error, hwnd),
                Err(error) => ToolResult::error(format!("desktop key task failed: {error}")),
            };
        }
        let mods = modifiers;
        let (elem_idx, hwnd_opt, admitted) = resolved.into_parts(window_id);
        if let Some(refusal) = super::impl_::refuse_if_unanswered(pid, &admitted, "press_key").await
        {
            return refusal;
        }

        let px_focus = point.is_some();
        let hwnd = match super::impl_::keyboard_target(
            self,
            pid,
            hwnd_opt,
            point,
            &call,
            delivery.is_foreground(),
        )
        .await
        {
            Ok(hwnd) => hwnd,
            Err(error) => return error,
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
                    "✅ Pressed {key_display_for_result} on pid {pid} via UIA \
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
                Ok(Err(e)) => {
                    let message = e.to_string();
                    if message.starts_with(crate::input::UIA_UIPI_BLOCKED) {
                        xaml_uipi_blocked(hwnd, message)
                    } else {
                        xaml_background_unavailable(
                            hwnd,
                            &key_display_for_result,
                            &format!("the UIA accelerator route failed: {message}"),
                        )
                    }
                }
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
            // An unmodified arrow can step a collapsed HTML select without
            // moving focus. Never try it on a window-wide or pixel target.
            use windows::Win32::UI::Accessibility::UIA_ComboBoxControlTypeId;
            if let Some(target) = admitted
                .as_ref()
                .filter(|target| {
                    is_select_step(&key, has_modifiers, px_focus)
                        && target.cached_control_type() == Some(UIA_ComboBoxControlTypeId)
                        && crate::input::is_chromium_target_window(hwnd)
                })
                .cloned()
            {
                let _guard = match super::impl_::background_guard(Some(hwnd), true).await {
                    Ok(guard) => guard,
                    Err(refusal) => return refusal,
                };
                if let Some(refusal) =
                    super::impl_::refuse_if_window_unanswered(hwnd, "press_key").await
                {
                    return refusal;
                }
                let sent = spawn_blocking(move || -> anyhow::Result<Option<(i32, i32)>> {
                    let point =
                        crate::uia::windows_enum::focused_select_bounded(pid, hwnd, &target)
                            .map_err(|()| anyhow::anyhow!("the combo box did not respond"))?
                            .ok_or_else(|| {
                                anyhow::anyhow!("the target is not a focused, collapsed select")
                            })?;
                    use windows::Win32::Foundation::HWND;
                    use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
                    use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindowVisible};
                    let root = HWND(hwnd as *mut _);
                    if crate::win32::window_owner_pid(hwnd) != Some(pid)
                        || !crate::input::is_chromium_target_window(hwnd)
                        || unsafe {
                            !IsWindowEnabled(root).as_bool()
                                || !IsWindowVisible(root).as_bool()
                                || IsIconic(root).as_bool()
                        }
                        || super::impl_::refuse_blocked_window(pid, hwnd, None, "press_key")
                            .is_some()
                    {
                        anyhow::bail!("the target window changed or takes no input");
                    }
                    // Checked after the target itself: uncovering the window
                    // only helps a select that would take the key.
                    if crate::input::delivery::chromium_window_is_occluded(hwnd) {
                        return Ok(None);
                    }
                    cua_driver_core::desktop_state::Dispatch::current().admit()?;
                    crate::input::keyboard::post_key_to_hwnd(hwnd, &key, &[])?;
                    Ok(Some(point))
                })
                .await;
                match sent {
                    Ok(Ok(None)) => {
                        return crate::input::delivery::background_occluded_chromium_error(
                            hwnd,
                            "press_key",
                        )
                    }
                    Ok(Ok(Some((x, y)))) => {
                        position_keyboard_cursor(
                            &self.state,
                            &call,
                            hwnd,
                            Some((x.into(), y.into())),
                        )
                        .await;
                        return ToolResult::text("Posted one arrow to the focused combo box. Check the selection before continuing.")
                            .with_structured(json!({"path":"post_message","effect":"unverifiable","delivery_mode":"background"}));
                    }
                    Ok(Err(error)) => {
                        return crate::input::delivery::background_injection_error(
                            hwnd, event_kind, &error,
                        )
                    }
                    Err(error) => {
                        return crate::input::delivery::background_injection_error(
                            hwnd,
                            event_kind,
                            &crate::input::inject::StrokeInterrupted(format!(
                                "the key outcome is unknown ({error}); check the selection first"
                            ))
                            .into(),
                        )
                    }
                }
            }
            // A menu command applies to the entire window. Never substitute
            // it for input aimed at a control or a guessed window of the PID.
            if has_modifiers
                && elem_idx.is_none()
                && point.is_none()
                && !call.desktop_scope
                && window_id == Some(hwnd)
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
            position_keyboard_cursor(&self.state, &call, hwnd, element_center).await;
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
            // Release the outer guard before the shared pixel helper. The click handler
            // owns a guard around the click itself, then releases it before its
            // renderer settle period. This is the exact route already proven by
            // the PX background cell, including targeted injection fallback.
            drop(noact.take());
            let click = cua_driver_core::os_backend::FocusClick {
                pid,
                window_id: Some(hwnd),
                point: (px as f64, py as f64),
                parent: &call,
                native: true,
            };
            if let Err(error) = click.send(self, false).await {
                return error;
            }
        }
        let key_display = key.clone();
        // Foreground is an explicit request for system-queue delivery, even
        // after a pixel focus click under DesktopMode::Background (where the
        // focus click has already restored the prior foreground window).
        if uses_send_input(delivery, px_focus) {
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
                    "✅ Sent {key_display} via SendInput on pid {pid} (delivery_mode:foreground)."
                )),
                Ok(Err(e)) => foreground_input_error(e, hwnd),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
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
                "📨 Sent {key_display} to pid {pid} via PostMessage (not verified). \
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
    use super::{element_in_embedded_webview, px_focus_drops_background_key, uses_send_input};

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
    fn xaml_uipi_refusal_reports_refused_without_foreground_escalation() {
        let refusal = format!(
            "{}: window 0x10 (pid 42) blocked",
            crate::input::UIA_UIPI_BLOCKED
        );
        let result = super::xaml_uipi_blocked(0x10, refusal);
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], "background_uipi_blocked");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["window_id"], 0x10);
        assert_eq!(structured["event_kind"], "key_combo");
        assert!(structured.get("escalation").is_none());
    }

    #[test]
    fn px_focus_refuses_background_chords_without_blocking_plain_keys() {
        assert!(!px_focus_drops_background_key(false, false));
        assert!(!px_focus_drops_background_key(false, true));
        assert!(!px_focus_drops_background_key(true, false));
        assert!(px_focus_drops_background_key(true, true));
    }

    #[test]
    fn foreground_delivery_uses_send_input_with_and_without_px_focus() {
        use crate::input::delivery::DeliveryMode;
        use cua_driver_core::desktop_state::DesktopMode;

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("current-thread tokio runtime");
        for mode in [DesktopMode::Background, DesktopMode::Foreground] {
            rt.block_on(mode.scope(async {
                assert_eq!(DesktopMode::current(), mode);
                for px_focus in [false, true] {
                    assert!(uses_send_input(DeliveryMode::Foreground, px_focus));
                    assert!(!uses_send_input(
                        DeliveryMode::BackgroundPreferred,
                        px_focus
                    ));
                    assert!(!uses_send_input(DeliveryMode::BackgroundStrict, px_focus));
                }
            }));
        }
    }
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_contract::{ScrollBy, ScrollDirection};
use cua_driver_core::protocol::ToolResult;

use super::impl_::bitmap_to_screen;

// An indexed action may already have reached the UIA provider. Never
// substitute a posted wheel for it, even when a point was also supplied.
fn explicit_wheel_point(indexed: bool, window: Option<u64>, hwnd: u64, x: f64, y: f64) -> bool {
    !indexed && window == Some(hwnd) && x.is_finite() && y.is_finite() && x >= 0.0 && y >= 0.0
}

#[test]
fn background_wheel_never_replays_an_indexed_scroll_or_guesses_a_window() {
    assert!(explicit_wheel_point(false, Some(7), 7, 0.0, 1.5));
    assert!(!explicit_wheel_point(true, Some(7), 7, 0.0, 1.5));
    assert!(!explicit_wheel_point(false, None, 7, 0.0, 1.5));
    assert!(!explicit_wheel_point(false, Some(8), 7, 0.0, 1.5));
    for invalid in [-0.1, f64::NAN, f64::INFINITY] {
        assert!(!explicit_wheel_point(false, Some(7), 7, invalid, 1.5));
        assert!(!explicit_wheel_point(false, Some(7), 7, 0.0, invalid));
    }
}

impl super::backend::Native {
    pub(super) async fn deliver_scroll(
        &self,
        input: cua_driver_core::os_backend::Input<Self, cua_driver_core::os_backend::Scroll>,
    ) -> ToolResult {
        use cua_driver_core::os_backend::{Input, Scroll};
        let Input {
            call,
            action,
            desktop,
            pid,
            window_id,
            element: resolved,
            point,
        } = input;
        let delivery = call.delivery;
        let Scroll {
            direction,
            by,
            amount,
        } = action;
        use crate::input::delivery::{DeliveryMode, EventKind};
        let amount = amount as u32;
        let (x, y) = action.delta(amount as i32);
        // SendInput takes positive detents to the right or up.
        let horizontal = x != 0;
        let ticks = if horizontal { x } else { -y };
        let direction_display = direction.as_str();
        if desktop {
            let (sx, sy) = point.expect("desktop scroll requires a point");
            let (sx, sy) = (sx as i32, sy as i32);
            let result = cua_driver_core::desktop_state::spawn_blocking(move || {
                crate::input::send_wheel_synthesized(sx, sy, ticks, horizontal)
            })
            .await;
            return match result {
                Ok(Ok(())) => ToolResult::text(format!(
                    "✅ Scrolled {direction_display} via SendInput wheel ({amount} tick(s)) at screen ({sx},{sy}) (desktop scope)."
                )),
                Ok(Err(e)) => ToolResult::error(e.to_string()),
                Err(e)     => ToolResult::error(format!("Task error: {e}")),
            };
        }

        let (elem_idx, hwnd_opt, admitted) = resolved.into_parts(window_id);
        if let Some(refusal) = super::impl_::refuse_if_unanswered(pid, &admitted, "scroll").await {
            return refusal;
        }
        let hwnd = match super::impl_::input_window(pid, hwnd_opt).await {
            Ok(hwnd) => hwnd,
            Err(error) => return error,
        };
        // WebView2/Tauri hosts can expose the indexed scroll container through
        // UIA while their top-level HWND ignores WM_VSCROLL. Prefer the
        // accessibility channel for an indexed target; the message path below
        // remains the fallback for native Win32 scrollbars. A Chromium top
        // level is refused only after this route fails (see the
        // `would_be_silently_dropped` check below), never before it.
        if let Some(idx) = elem_idx {
            let prev_fg_addr = if delivery.is_background() {
                Some(unsafe {
                    windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow().0 as isize
                })
            } else {
                None
            };
            let _noact =
                match super::impl_::background_guard(Some(hwnd), delivery.is_background()).await {
                    Ok(guard) => guard,
                    Err(refusal) => return refusal,
                };
            // Shield the host from self-activating while the scroll is handled
            // (same mechanism as the UIA Invoke path). Skipped when the target
            // already is the foreground window: nothing can be stolen then, and
            // disabling the window the user is in would swallow their input.
            let shield_hwnd = match prev_fg_addr {
                Some(previous) => {
                    use windows::Win32::Foundation::HWND;
                    use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GA_ROOT};
                    let target_root = unsafe { GetAncestor(HWND(hwnd as *mut _), GA_ROOT) };
                    let previous_root = unsafe { GetAncestor(HWND(previous as *mut _), GA_ROOT) };
                    if target_root.0.is_null() || target_root == previous_root {
                        0
                    } else {
                        hwnd as isize
                    }
                }
                None => 0,
            };
            let settle = if delivery.is_background() {
                std::time::Duration::from_millis(50)
            } else {
                std::time::Duration::ZERO
            };
            let uia_result = cua_driver_core::desktop_state::spawn_blocking({
                let admitted = admitted.clone();
                move || {
                    let _admission = &admitted;
                    let retained = admitted.as_ref().ok_or_else(|| {
                        anyhow::anyhow!("element [{idx}] is not in the UIA cache")
                    })?;
                    if !retained.is_uia() {
                        anyhow::bail!("element [{idx}] is not a UIA scroll element");
                    }
                    unsafe {
                        crate::uia::scroll::scroll_element(
                            retained.as_ptr(),
                            direction_display,
                            amount,
                            shield_hwnd,
                            settle,
                        )
                    }
                }
            })
            .await;
            if matches!(uia_result, Ok(Ok(()))) {
                if delivery.is_background() {
                    // The shield and WS_EX_NOACTIVATE stayed armed through the
                    // settle inside the UIA call; this only repairs a host that
                    // still got activated (never expected, kept as a fail-safe).
                    if let Some(previous_addr) = prev_fg_addr {
                        use windows::Win32::Foundation::HWND;
                        use windows::Win32::UI::WindowsAndMessaging::{
                            GetAncestor, GetForegroundWindow, GA_ROOT,
                        };
                        let previous = HWND(previous_addr as *mut _);
                        let current = unsafe { GetForegroundWindow() };
                        let current_root = unsafe { GetAncestor(current, GA_ROOT) };
                        let target_root = unsafe { GetAncestor(HWND(hwnd as *mut _), GA_ROOT) };
                        if !previous.0.is_null()
                            && current != previous
                            && !target_root.0.is_null()
                            && current_root == target_root
                        {
                            unsafe {
                                crate::input::force_foreground_attached(previous);
                                std::thread::sleep(std::time::Duration::from_millis(12));
                                crate::input::force_foreground_attached(previous);
                            }
                        }
                    }
                }
                return ToolResult::text(format!(
                    "Scrolled {direction_display} {amount} ticks via UIA (delivery_mode:background)."
                ))
                .with_structured(serde_json::json!({
                    "path": "uia",
                    "verified": false,
                    "delivery_mode": "background"
                }));
            }
        }

        let ticks = if by == ScrollBy::Page {
            ticks * 3
        } else {
            ticks
        };
        if let Some((x, y)) = point.filter(|_| delivery.is_background()) {
            // WM_*SCROLL addresses the window's scrollbar. Chromium instead
            // needs a wheel message for the specific panel under this point.
            if !explicit_wheel_point(elem_idx.is_some(), window_id, hwnd, x, y)
                || !crate::input::is_chromium_target_window(hwnd)
            {
                return crate::input::delivery::background_unavailable_error(
                    hwnd,
                    EventKind::MouseScroll,
                );
            }
            let (px, py) = match super::scroll_coordinates::window_bitmap_point(
                &self.state.snapshots,
                &call,
                pid,
                hwnd,
                x,
                y,
            ) {
                Ok(point) => point,
                Err(refusal) => return refusal,
            };
            let refuse = |cause: String| {
                crate::input::delivery::background_unavailable_error_with_cause(
                    hwnd,
                    EventKind::MouseScroll,
                    cause,
                )
            };
            let Some(origin) = crate::capture::window_capture_origin(hwnd) else {
                return refuse("Window origin unavailable. No wheel sent.".into());
            };
            let (Some(sx), Some(sy)) = (origin.0.checked_add(px), origin.1.checked_add(py)) else {
                return refuse("Invalid wheel point. No input sent.".into());
            };
            if let Some(refusal) = super::impl_::refuse_if_window_unanswered(hwnd, "scroll").await {
                return refusal;
            }
            let _guard = match super::impl_::background_guard(Some(hwnd), true).await {
                Ok(guard) => guard,
                Err(refusal) => return refusal,
            };
            let receiver = match crate::input::mouse::wheel_receiver(hwnd, pid, sx, sy) {
                Ok(receiver) => receiver,
                Err(e) => return refuse(e.to_string()),
            };
            super::impl_::position_keyboard_cursor(
                &self.state,
                &call,
                hwnd,
                Some((sx.into(), sy.into())),
            )
            .await;
            // A covered Chromium page ignores the posted wheel. Check after the
            // glide, which gives another window time to cover this one.
            if crate::input::delivery::chromium_window_is_occluded(hwnd) {
                return crate::input::delivery::background_occluded_chromium_error(hwnd, "scroll");
            }
            let result = cua_driver_core::desktop_state::spawn_blocking(move || {
                anyhow::ensure!(
                    crate::capture::window_capture_origin(hwnd) == Some(origin),
                    "Window moved. No wheel sent."
                );
                crate::input::mouse::post_wheel(hwnd, pid, receiver, (sx, sy), ticks, horizontal)
            })
            .await;
            return match result {
                Ok(Ok(())) => ToolResult::text("Posted a wheel event at the requested window point. Check the scroll position.")
                    .with_structured(serde_json::json!({"path":"post_message","effect":"unverifiable","delivery_mode":"background"})),
                Ok(Err(e)) => refuse(e.to_string()),
                Err(e) => crate::input::delivery::background_injection_error(
                    hwnd,
                    EventKind::MouseScroll,
                    &crate::input::inject::StrokeInterrupted(format!(
                        "the wheel outcome is unknown ({e}); check the scroll position first"
                    ))
                    .into(),
                ),
            };
        }

        // delivery_mode:"background" — WM_VSCROLL/HSCROLL is silently dropped by
        // Chromium and may be by GTK. Surface the standard structured
        // background_unavailable error: its remediation (bring_to_front +
        // delivery_mode:"foreground") is now a real recovery because scroll's
        // foreground path is implemented below (SendInput wheel reaches the
        // Chromium/GTK targets PostMessage can't).
        if delivery.is_background()
            && crate::input::delivery::would_be_silently_dropped(hwnd, EventKind::MouseScroll)
        {
            return crate::input::delivery::background_unavailable_error(
                hwnd,
                EventKind::MouseScroll,
            );
        }
        // delivery_mode:"foreground" — SendInput MOUSEEVENTF_WHEEL at the target
        // window's screen center (send_wheel_synthesized). The wheel routes to
        // the window under the cursor — queue-origin input Chromium/GTK accept —
        // so it lands where PostMessage WM_*SCROLL is dropped. Mirrors the
        // desktop-scope wheel branch above; `by` (line/page) folds into the tick
        // count (page ≈ 3 detents).
        if delivery == DeliveryMode::Foreground {
            let center = if let Some((x, y)) = point {
                let (x, y) = match super::scroll_coordinates::window_bitmap_point(
                    &self.state.snapshots,
                    &call,
                    pid,
                    hwnd,
                    x,
                    y,
                ) {
                    Ok(point) => point,
                    Err(refusal) => return refusal,
                };
                Some(bitmap_to_screen(hwnd, x, y))
            } else {
                cua_driver_core::desktop_state::spawn_blocking({
                    let admitted = admitted.clone();
                    move || {
                        let _admission = &admitted;
                        use crate::win32::windows::{lookup_window_for_pid, PidWindowLookup};
                        match lookup_window_for_pid(pid, hwnd) {
                            PidWindowLookup::Found(w) => {
                                Some((w.x + w.width / 2, w.y + w.height / 2))
                            }
                            _ => None,
                        }
                    }
                })
                .await
                .ok()
                .flatten()
            };
            let (cx, cy) = match center {
                Some(c) => c,
                None => {
                    return ToolResult::error(format!(
                        "scroll: could not resolve on-screen bounds for window {hwnd:#x} \
                     (pid {pid}) to target the wheel. The window may be minimized or \
                     off-screen — call bring_to_front first."
                    ))
                }
            };
            let tick_disp = ticks.abs();
            let result = cua_driver_core::desktop_state::spawn_blocking({
                let admitted = admitted.clone();
                move || {
                    let _admission = &admitted;
                    crate::input::send_wheel_synthesized(cx, cy, ticks, horizontal)
                }
            })
            .await;
            return match result {
                Ok(Ok(())) => ToolResult::text(format!(
                    "✅ Scrolled {direction_display} via SendInput wheel ({tick_disp} tick(s)) at \
                     screen ({cx},{cy}) (delivery_mode:foreground)."
                )),
                Ok(Err(e)) => ToolResult::error(e.to_string()),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }

        let result = cua_driver_core::desktop_state::spawn_blocking({
            let admitted = admitted.clone();
            move || -> anyhow::Result<&'static str> {
                let _admission = &admitted;
                use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
                use windows::Win32::UI::WindowsAndMessaging::{
                    PostMessageW, SB_LINEDOWN, SB_LINELEFT, SB_LINERIGHT, SB_LINEUP, SB_PAGEDOWN,
                    SB_PAGELEFT, SB_PAGERIGHT, SB_PAGEUP, WM_HSCROLL, WM_VSCROLL,
                };

                let hwnd_win = HWND(hwnd as *mut _);
                let (msg, code, mechanism) = match (direction, by) {
                    (ScrollDirection::Up, ScrollBy::Line) => (WM_VSCROLL, SB_LINEUP, "SB_LINEUP"),
                    (ScrollDirection::Up, ScrollBy::Page) => (WM_VSCROLL, SB_PAGEUP, "SB_PAGEUP"),
                    (ScrollDirection::Down, ScrollBy::Line) => {
                        (WM_VSCROLL, SB_LINEDOWN, "SB_LINEDOWN")
                    }
                    (ScrollDirection::Down, ScrollBy::Page) => {
                        (WM_VSCROLL, SB_PAGEDOWN, "SB_PAGEDOWN")
                    }
                    (ScrollDirection::Left, ScrollBy::Line) => {
                        (WM_HSCROLL, SB_LINELEFT, "SB_LINELEFT")
                    }
                    (ScrollDirection::Left, ScrollBy::Page) => {
                        (WM_HSCROLL, SB_PAGELEFT, "SB_PAGELEFT")
                    }
                    (ScrollDirection::Right, ScrollBy::Line) => {
                        (WM_HSCROLL, SB_LINERIGHT, "SB_LINERIGHT")
                    }
                    (ScrollDirection::Right, ScrollBy::Page) => {
                        (WM_HSCROLL, SB_PAGERIGHT, "SB_PAGERIGHT")
                    }
                };
                for _ in 0..amount {
                    unsafe {
                        PostMessageW(Some(hwnd_win), msg, WPARAM(code.0 as usize), LPARAM(0))?;
                    }
                }
                Ok(mechanism)
            }
        })
        .await;

        match result {
            Ok(Ok(mech_name)) => ToolResult::text(format!(
                "✅ Scrolled pid {pid} {direction_display} via {amount}× {mech_name} message(s)."
            )),
            Ok(Err(e)) => ToolResult::error(e.to_string()),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
}

#[cfg(test)]
mod element_refusal_tests {
    use crate::tools::impl_::ToolState;
    use cua_driver_core::tool::Tool;

    #[tokio::test]
    #[ignore = "needs a live UIA root (interactive desktop); drives the per-process gate"]
    async fn an_element_scroll_refuses_while_its_app_holds_the_read_gate() {
        let pid = u32::MAX - 5;
        let state = ToolState::new(None);
        let snapshot =
            state
                .snapshots
                .publish(pid as i32, 0, crate::tools::impl_::live_uia_root_snapshot());
        let tool = state.tool(cua_driver_core::os_backend::Operation::Scroll);
        let release = crate::uia::windows_enum::hold_process_gate(pid);
        let result = tool
            .invoke(serde_json::json!({
                "pid": pid,
                "element_token": cua_driver_core::element_token::token_for(snapshot, 0),
                "direction": "down",
            }))
            .await;
        release.send(()).unwrap();
        assert_eq!(
            result
                .structured_content
                .as_ref()
                .map(|value| value["code"].clone()),
            Some(serde_json::json!("app_unresponsive")),
            "{result:?}"
        );
    }
}

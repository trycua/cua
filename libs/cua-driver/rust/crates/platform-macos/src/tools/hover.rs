// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The buttonless branch of `click`. An overlay move never presses a button.

use super::backend::Native;
use cua_driver_core::{
    action_record::{ActionExecutionRecord, ActionTransport},
    protocol::ToolResult,
};

impl Native {
    pub(super) async fn move_pointer(
        &self,
        hover: cua_driver_core::os_backend::Hover,
    ) -> ToolResult {
        let cua_driver_core::os_backend::Hover {
            call,
            point: (x, y),
            desktop,
            window,
            ..
        } = hover;
        if desktop {
            let (x, y) = super::desktop_screenshot_point(x, y);
            if let Some(refusal) =
                super::desktop_pointer_guard::check("hover", &call, vec![(x, y)]).await
            {
                return refusal;
            }
            let result =
                tokio::task::spawn_blocking(move || crate::input::mouse::move_cursor_desktop(x, y))
                    .await;
            let note = tokio::task::spawn_blocking(move || inactive_app_under_point(x, y))
                .await
                .ok()
                .flatten()
                .map(|app| inactive_app_note(&app))
                .unwrap_or_default();
            return match result {
                Ok(Ok(())) => ToolResult::text(format!(
                    "Moved the real desktop pointer to ({x:.1}, {y:.1}).{note}"
                ))
                .with_action_record(ActionExecutionRecord::cursor_move(
                    ActionTransport::MacosCgEventHid,
                    &call,
                )),
                Ok(Err(error)) => {
                    ToolResult::error(format!("desktop pointer move failed: {error}"))
                }
                Err(error) => ToolResult::error(format!("desktop pointer task failed: {error}")),
            };
        }
        if let Some(window) = window {
            return self
                .move_over_window(&call, window.pid as i32, window.id as u32, (x, y))
                .await;
        }
        if !self.state.cursor_overlay_available {
            return self.state.cursor_overlay_unavailable();
        }
        let cursor_id = super::cursor_tools::resolve_cursor_key(&call);
        crate::cursor::overlay::send_command(
            cursor_id.clone(),
            cursor_overlay::OverlayCommand::Unpin,
        );

        self.state.cursor_registry.update_position(&cursor_id, x, y);
        // Drive the DRAWN cursor via the same path as click's animation. A raw
        // `MoveTo` doesn't reliably bring a brand-new session cursor on-screen —
        // it sits at the off-screen sentinel until a click seeds it, so the
        // visible cursor wouldn't move (the reported position would, but the
        // overlay wouldn't). `animate_cursor_to` seeds the sentinel on-screen
        // then glides in, identical to `click`. No-op for an empty (anonymous)
        // key or when the overlay is disabled for this cursor.
        crate::cursor::overlay::animate_cursor_to(cursor_id.clone(), x, y, None);
        ToolResult::text(format!(
            "Agent cursor '{cursor_id}' moved to ({x:.1}, {y:.1})."
        ))
        .with_action_record(ActionExecutionRecord::cursor_move(
            ActionTransport::AgentCursorOverlay,
            &call,
        ))
    }
}

impl Native {
    /// `target: {kind: "window", pid, window_id}`: x/y are window-local
    /// screenshot pixels, as for `click`. Moves the agent cursor there. It
    /// sends no input: AppKit derives hover (tracking areas, tooltips) from
    /// the real pointer, and pointer-move events posted to a background app
    /// do not reach its tracking areas (VM check, 11 Oct 2026: BenchLab saw no
    /// hover through the SkyLight, public or both routes).
    async fn move_over_window(
        &self,
        call: &cua_driver_core::call::Call,
        pid: i32,
        wid: u32,
        (x, y): (f64, f64),
    ) -> ToolResult {
        // The overlay only draws the agent cursor. Hover routes (the real
        // pointer on request, AXShowAlternateUI, an Electron page) do not
        // need it, so a runtime without one still hovers; it just draws
        // nothing.
        let overlay = self.state.cursor_overlay_available;
        let ratio = match super::screenshot_scale(&self.state, call, pid, Some(wid)) {
            Ok(ratio) => ratio,
            Err(refusal) => return refusal,
        };
        let frame = match super::px_frame::resolve_or_refuse(pid, wid).await {
            Ok(frame) => frame,
            Err(refusal) => return refusal,
        };
        let ((screen_x, screen_y), local) = frame.to_screen(x * ratio, y * ratio);
        if let Err(refusal) = super::px_frame::refuse_outside("hover", wid, local, &frame.bounds) {
            return refusal;
        }
        let cursor_id = super::cursor_tools::resolve_cursor_key(call);
        if overlay {
            crate::cursor::overlay::send_command(
                cursor_id.clone(),
                cursor_overlay::OverlayCommand::PinAbove(wid as u64),
            );
            crate::cursor::overlay::animate_cursor_to(cursor_id.clone(), screen_x, screen_y, None);
        }
        self.state
            .cursor_registry
            .update_position(&cursor_id, screen_x, screen_y);
        let undrawn = if overlay {
            ""
        } else {
            " The agent cursor overlay is unavailable here, so none was drawn."
        };
        // An explicit foreground request hands over the real pointer: macOS
        // apps track hover and show tooltips from it, so this is the only
        // way to reveal a hover-only control or a tooltip in a window the
        // user is not about to use. The window point maps to the screen the
        // same way a click's does, so the caller needs no desktop coordinates.
        if call.delivery.is_foreground() {
            return self
                .hover_with_real_pointer(call, pid, wid, (x, y), (screen_x, screen_y), overlay)
                .await;
        }
        if crate::apps::frontmost_pid() == Some(pid) {
            return ToolResult::text(format!(
                "Agent cursor '{cursor_id}' moved over window {wid} at ({x:.0}, {y:.0}); the real \
                 pointer did not move. To hover (hover-only controls, tooltips), repeat this call \
                 with delivery_mode:\"foreground\": it moves the real pointer to the same point, \
                 so use it only when nobody is using this screen or the user agreed.{undrawn}"
            ))
            .with_action_record(ActionExecutionRecord::cursor_move(
                ActionTransport::AgentCursorOverlay,
                call,
            ));
        }
        // Background app: try the hover routes that leave the real pointer alone.
        let chromium = tokio::task::spawn_blocking(move || {
            super::type_text::is_chromium_identity(
                &crate::apps::bundle_id_for_pid(pid).unwrap_or_default(),
            )
        })
        .await
        .unwrap_or(false);
        let ax = tokio::task::spawn_blocking(move || {
            crate::input::hover::reveal_alternate_ui(pid, wid, screen_x, screen_y)
        })
        .await
        .ok()
        .flatten();
        if let Some(reveal) = ax {
            let label = if reveal.label.is_empty() {
                String::new()
            } else {
                format!(" \"{}\"", reveal.label)
            };
            let revealed = reveal.revealed_new_controls();
            if !revealed && chromium {
                return browser_hover_result(&cursor_id, call, wid, x, y);
            }
            let outcome = if revealed {
                format!(
                    "Revealed the hover-only controls of {}{label} through AXShowAlternateUI \
                     ({} new element(s)), without the real pointer, focus or raise. Call \
                     get_window_state to see them; hovering elsewhere hides them again.",
                    reveal.role,
                    reveal.elements_after.saturating_sub(reveal.elements_before)
                )
            } else {
                format!(
                    "Sent AXShowAlternateUI to {}{label}, the background hover route, but no new \
                     control appeared in its accessibility tree, so it may have no hover-only \
                     controls. The real pointer did not move.",
                    reveal.role
                )
            };
            return ToolResult::text(format!(
                "Agent cursor '{cursor_id}' moved over window {wid} at ({x:.0}, {y:.0}). {outcome}{undrawn}"
            ))
            .with_action_record(ActionExecutionRecord::cursor_move(
                ActionTransport::AgentCursorOverlay,
                call,
            ));
        }
        if tokio::task::spawn_blocking(move || crate::browser::is_electron(pid))
            .await
            .unwrap_or(false)
        {
            let js = crate::input::hover::electron_hover_js(wid, local.0, local.1);
            if let Ok(reply) = crate::browser::execute_main(&js, pid).await {
                if crate::input::hover::electron_hover_delivered(&reply) {
                    return ToolResult::text(format!(
                        "Agent cursor '{cursor_id}' moved over window {wid} at ({x:.0}, {y:.0}). \
                         Hovered the Electron page there with webContents.sendInputEvent, without \
                         the real pointer, focus or raise. Hover effects in the page update; \
                         native tooltips do not show."
                    ))
                    .with_action_record(ActionExecutionRecord::cursor_move(
                        ActionTransport::AgentCursorOverlay,
                        call,
                    ));
                }
            }
        }
        if chromium {
            return browser_hover_result(&cursor_id, call, wid, x, y);
        }
        ToolResult::text(format!(
            "Agent cursor '{cursor_id}' moved over window {wid} at ({x:.0}, {y:.0}); the real \
             pointer did not move.{BACKGROUND_HOVER_NOTE}{undrawn}"
        ))
        .with_action_record(ActionExecutionRecord::cursor_move(
            ActionTransport::AgentCursorOverlay,
            call,
        ))
    }
}

impl Native {
    /// `delivery_mode:"foreground"` with a window target: move the real
    /// pointer to the window point so the app sees a hover.
    async fn hover_with_real_pointer(
        &self,
        call: &cua_driver_core::call::Call,
        pid: i32,
        wid: u32,
        window_point: (f64, f64),
        screen_point: (f64, f64),
        overlay: bool,
    ) -> ToolResult {
        let (x, y) = window_point;
        let (screen_x, screen_y) = screen_point;
        let moved = tokio::task::spawn_blocking(move || {
            crate::input::mouse::move_cursor_desktop(screen_x, screen_y)
        })
        .await;
        match moved {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                return ToolResult::error(format!("desktop pointer move failed: {error}"))
            }
            Err(error) => {
                return ToolResult::error(format!("desktop pointer task failed: {error}"))
            }
        }
        let covered = if crate::apps::frontmost_pid() == Some(pid) {
            String::new()
        } else {
            tokio::task::spawn_blocking(move || inactive_app_under_point(screen_x, screen_y))
                .await
                .ok()
                .flatten()
                .map(|app| inactive_app_note(&app))
                .unwrap_or_default()
        };
        let drawn = if overlay {
            ""
        } else {
            " The agent cursor overlay is unavailable here, so none was drawn."
        };
        ToolResult::text(format!(
            "Moved the real pointer over window {wid} at ({x:.0}, {y:.0}) (screen point \
             {screen_x:.0}, {screen_y:.0}). The app sees a hover now: hover-only controls \
             appear and tooltips show after about a second, so call get_window_state to read \
             them. The pointer stays there until you move it.{covered}{drawn}"
        ))
        .with_action_record(ActionExecutionRecord::cursor_move(
            ActionTransport::MacosCgEventHid,
            call,
        ))
    }
}

/// A window-target move over a background Chromium browser: the page saw no
/// hover, and the browser tools are the route that delivers one without the
/// user's pointer. Bench v2 PR-03 agents read the generic note's desktop
/// option as the way forward and moved the user's pointer.
fn browser_hover_result(
    cursor_id: &str,
    call: &cua_driver_core::call::Call,
    wid: u32,
    x: f64,
    y: f64,
) -> ToolResult {
    ToolResult::text(format!(
        "Agent cursor '{cursor_id}' moved over window {wid} at ({x:.0}, {y:.0}); the real \
         pointer did not move and the page saw no hover. {BROWSER_HOVER_NOTE}"
    ))
    .with_action_record(ActionExecutionRecord::cursor_move(
        ActionTransport::AgentCursorOverlay,
        call,
    ))
}

/// The browser route for hover on a background web page.
const BROWSER_HOVER_NOTE: &str = "This is a web browser page: hover it with the browser tools, \
     which reach the page without the user's pointer. Call get_browser_state with this pid and \
     window_id, then browser_cdp with Input.dispatchMouseEvent (mouseMoved) and viewport x,y. If get_browser_state refuses, make the browser_prepare call in its \
     detail.next_call. A desktop-scope hover would move the user's pointer and refuses \
     over a background app.";

/// What a window-target move does not do for a background app.
const BACKGROUND_HOVER_NOTE: &str = " The app is in the background, so it sees no hover: \
     macOS apps track hover and show tooltips from the real pointer, and nothing under this \
     point offers a background route (no AXShowAlternateUI, not an Electron page). For a web \
     page in Chrome use browser_cdp with Input.dispatchMouseEvent. A control that only appears on hover, or a \
     tooltip, cannot be revealed without the user's pointer (scope:\"desktop\") or the app in \
     front (bring_to_front); use either only if the user allows it. Look first for the same \
     command elsewhere: a menu item, a context menu, a keyboard shortcut, or help text in \
     get_window_state.";

/// The app that owns the frontmost ordinary window under a desktop point,
/// when that app is not the active one. The driver's own windows (cursor
/// overlay) are skipped.
fn inactive_app_under_point(x: f64, y: f64) -> Option<String> {
    let own = std::process::id() as i32;
    let under = crate::windows::on_screen_descriptions()
        .into_iter()
        .find(|w| {
            w.layer == 0
                && w.is_on_screen
                && w.pid != own
                && x >= w.bounds.x
                && x < w.bounds.x + w.bounds.width
                && y >= w.bounds.y
                && y < w.bounds.y + w.bounds.height
        })?;
    (crate::apps::frontmost_pid() != Some(under.pid)).then_some(under.app_name)
}

/// Hover tracking reaches an inactive app, but AppKit shows native tooltips
/// only in the active one (VM check: 3/3 with the app active, 0/3 without).
fn inactive_app_note(app: &str) -> String {
    format!(
        " {app} is not the active app: hover effects update, but native tooltips only \
         appear in the active app. To read a tooltip, bring_to_front its window first, \
         move the pointer onto the control and wait about a second before looking."
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_background_hover_note_names_both_routes_and_the_alternatives() {
        let note = super::BACKGROUND_HOVER_NOTE;
        assert!(note.contains("scope:\"desktop\""));
        assert!(note.contains("bring_to_front"));
        assert!(note.contains("only if the user allows it"));
    }

    #[test]
    fn the_browser_hover_note_routes_to_the_browser_tools_not_the_desktop() {
        use cua_driver_core::action_record::{ActionExecutionRecord, ActionTransport};
        let call = Default::default();
        let result = super::browser_hover_result("default", &call, 659, 344.0, 450.0);
        let value = serde_json::to_value(&result).unwrap();
        let text = value["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("the page saw no hover"));
        assert!(text.contains("get_browser_state"));
        assert!(text.contains("browser_cdp with Input.dispatchMouseEvent (mouseMoved)"));
        assert!(text.contains("detail.next_call"));
        assert!(!text.contains("scope:\"desktop\""));
        assert_eq!(
            result.action_record,
            Some(ActionExecutionRecord::cursor_move(
                ActionTransport::AgentCursorOverlay,
                &call
            ))
        );
    }

    #[test]
    fn the_inactive_app_note_names_the_route_to_a_tooltip() {
        let note = super::inactive_app_note("BenchLab");
        assert!(note.starts_with(" BenchLab is not the active app"));
        assert!(note.contains("bring_to_front"));
    }

    #[tokio::test]
    async fn window_hover_does_not_refuse_when_overlay_is_unavailable() {
        use cua_driver_core::{os_backend::Operation, tool::Tool};
        use std::sync::Arc;
        let state = Arc::new(super::super::ToolState::new(false, true, None));
        for delivery_mode in [None, Some("foreground")] {
            let mut args = serde_json::json!({
                "button": "none",
                "pid": 1,
                "window_id": 2,
                "x": 10,
                "y": 20,
                "session": "test",
            });
            if let Some(mode) = delivery_mode {
                args["delivery_mode"] = serde_json::json!(mode);
            }
            let result = state.tool(Operation::Click).invoke(args).await;
            let code = result
                .structured_content
                .as_ref()
                .and_then(|v| v["code"].as_str());
            assert_eq!(
                code,
                Some("screenshot_context_missing"),
                "delivery_mode={delivery_mode:?}: {result:?}"
            );
        }
    }
}

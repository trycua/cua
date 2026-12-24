// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The buttonless branch of `click`. An overlay move never presses a button.

use super::click::ClickTool;
use cua_driver_core::{
    action_record::{ActionExecutionRecord, ActionTransport},
    protocol::ToolResult,
};
use serde_json::Value;

impl ClickTool {
    pub(super) async fn hover(&self, args: Value) -> ToolResult {
        let (x, y) = match cua_driver_core::tool_args::hover_point(&args) {
            Ok(point) => point,
            Err(error) => return error,
        };
        use cua_driver_core::tool_args::ArgsExt;
        if args.opt_str("scope").as_deref() == Some("desktop") {
            let (x, y) = super::desktop_screenshot_point(x, y);
            if let Some(refusal) =
                super::desktop_pointer_guard::check("hover", &args, vec![(x, y)]).await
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
                    &args,
                )),
                Ok(Err(error)) => {
                    ToolResult::error(format!("desktop pointer move failed: {error}"))
                }
                Err(error) => ToolResult::error(format!("desktop pointer task failed: {error}")),
            };
        }
        if let (Some(pid), Some(wid)) = (args.opt_i64("pid"), args.opt_u64("window_id")) {
            return self.move_over_window(&args, pid as i32, wid as u32).await;
        }
        if !self.state.cursor_overlay_available {
            return self.state.cursor_overlay_unavailable();
        }
        let cursor_id = super::cursor_tools::resolve_cursor_key(&args);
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
        crate::cursor::overlay::animate_cursor_to(cursor_id.clone(), x, y).await;
        ToolResult::text(format!(
            "Agent cursor '{cursor_id}' moved to ({x:.1}, {y:.1})."
        ))
        .with_action_record(ActionExecutionRecord::cursor_move(
            ActionTransport::AgentCursorOverlay,
            &args,
        ))
    }
}

impl ClickTool {
    /// `target: {kind: "window", pid, window_id}`: x/y are window-local
    /// screenshot pixels, as for `click`. Moves the agent cursor there. It
    /// sends no input: AppKit derives hover (tracking areas, tooltips) from
    /// the real pointer, and pointer-move events posted to a background app
    /// do not reach its tracking areas (VM check, 11 Oct 2026: BenchLab saw no
    /// hover through the SkyLight, public or both routes).
    async fn move_over_window(&self, args: &Value, pid: i32, wid: u32) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        if !self.state.cursor_overlay_available {
            return self.state.cursor_overlay_unavailable();
        }
        let (x, y) = match (args.require_f64("x"), args.require_f64("y")) {
            (Ok(x), Ok(y)) => (x, y),
            (Err(e), _) | (_, Err(e)) => return e,
        };
        let ratio = match super::screenshot_scale(&self.state, args, pid, Some(wid)) {
            Ok(ratio) => ratio,
            Err(refusal) => return refusal,
        };
        let frame = match super::px_frame::resolve_or_refuse(wid).await {
            Ok(frame) => frame,
            Err(refusal) => return refusal,
        };
        let (screen_x, screen_y, local_x, local_y) = frame.to_screen(x * ratio, y * ratio);
        if local_x < 0.0
            || local_y < 0.0
            || local_x > frame.bounds.width
            || local_y > frame.bounds.height
        {
            return ToolResult::error(format!(
                "hover: window-local point ({local_x:.1}, {local_y:.1}) pt lies outside \
                 window {wid}'s {:.0}×{:.0} pt frame. Re-read coordinates from a fresh \
                 get_window_state screenshot.",
                frame.bounds.width, frame.bounds.height
            ));
        }
        let cursor_id = super::cursor_tools::resolve_cursor_key(args);
        crate::cursor::overlay::send_command(
            cursor_id.clone(),
            cursor_overlay::OverlayCommand::PinAbove(wid as u64),
        );
        crate::cursor::overlay::animate_cursor_to(cursor_id.clone(), screen_x, screen_y).await;
        self.state
            .cursor_registry
            .update_position(&cursor_id, screen_x, screen_y);
        if crate::apps::frontmost_pid() == Some(pid) {
            return ToolResult::text(format!(
                "Agent cursor '{cursor_id}' moved over window {wid} at ({x:.0}, {y:.0}); the real \
                 pointer did not move."
            ))
            .with_action_record(ActionExecutionRecord::cursor_move(
                ActionTransport::AgentCursorOverlay,
                args,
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
                return browser_hover_result(&cursor_id, args, wid, x, y);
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
                "Agent cursor '{cursor_id}' moved over window {wid} at ({x:.0}, {y:.0}). {outcome}"
            ))
            .with_action_record(ActionExecutionRecord::cursor_move(
                ActionTransport::AgentCursorOverlay,
                args,
            ));
        }
        if tokio::task::spawn_blocking(move || crate::browser::is_electron(pid))
            .await
            .unwrap_or(false)
        {
            let js = crate::input::hover::electron_hover_js(wid, local_x, local_y);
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
                        args,
                    ));
                }
            }
        }
        if chromium {
            return browser_hover_result(&cursor_id, args, wid, x, y);
        }
        ToolResult::text(format!(
            "Agent cursor '{cursor_id}' moved over window {wid} at ({x:.0}, {y:.0}); the real \
             pointer did not move.{BACKGROUND_HOVER_NOTE}"
        ))
        .with_action_record(ActionExecutionRecord::cursor_move(
            ActionTransport::AgentCursorOverlay,
            args,
        ))
    }
}

/// A window-target move over a background Chromium browser: the page saw no
/// hover, and the browser tools are the route that delivers one without the
/// user's pointer. Bench v2 PR-03 agents read the generic note's desktop
/// option as the way forward and moved the user's pointer.
fn browser_hover_result(cursor_id: &str, args: &Value, wid: u32, x: f64, y: f64) -> ToolResult {
    ToolResult::text(format!(
        "Agent cursor '{cursor_id}' moved over window {wid} at ({x:.0}, {y:.0}); the real \
         pointer did not move and the page saw no hover. {BROWSER_HOVER_NOTE}"
    ))
    .with_action_record(ActionExecutionRecord::cursor_move(
        ActionTransport::AgentCursorOverlay,
        args,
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
    let under = crate::windows::visible_windows()
        .into_iter()
        .filter(|w| w.layer == 0 && w.is_on_screen && w.pid != own)
        .filter(|w| {
            let b = &w.bounds;
            x >= b.x && x < b.x + b.width && y >= b.y && y < b.y + b.height
        })
        .max_by_key(|w| w.z_index)?;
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
        let args = serde_json::json!({"pid": 8601, "window_id": 659, "x": 344.0, "y": 450.0});
        let result = super::browser_hover_result("default", &args, 659, 344.0, 450.0);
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
                &args
            ))
        );
    }

    #[test]
    fn the_inactive_app_note_names_the_route_to_a_tooltip() {
        let note = super::inactive_app_note("BenchLab");
        assert!(note.starts_with(" BenchLab is not the active app"));
        assert!(note.contains("bring_to_front"));
    }
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The buttonless branch of `click`. An overlay move never presses a button.

use super::backend::Native;
use cua_driver_core::{
    action_record::{ActionExecutionRecord, ActionTransport},
    background_input::refusal_codes::WINDOW_NOT_FOUND,
    desktop_state::{spawn_blocking, Window},
    fast_path::guard::Cover,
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
                spawn_blocking(move || crate::input::mouse::move_cursor_desktop(x, y)).await;
            let note = spawn_blocking(move || inactive_app_under_point(x, y))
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
        let undrawn = undrawn_overlay_note(overlay);
        // An explicit foreground request hands over the real pointer: macOS
        // apps track hover and show tooltips from it, so this is the only
        // way to reveal a hover-only control or a tooltip in a window the
        // user is not about to use. The window point maps to the screen the
        // same way a click's does, so the caller needs no desktop coordinates.
        if call.delivery.is_foreground() {
            return self
                .hover_with_real_pointer(call, pid, wid, (x, y), (screen_x, screen_y), &cursor_id)
                .await;
        }
        self.move_overlay_cursor(&cursor_id, wid, screen_x, screen_y);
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
                return browser_hover_result(&cursor_id, call, wid, x, y, undrawn);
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
                         native tooltips do not show.{undrawn}"
                    ))
                    .with_action_record(ActionExecutionRecord::cursor_move(
                        ActionTransport::AgentCursorOverlay,
                        call,
                    ));
                }
            }
        }
        if chromium {
            return browser_hover_result(&cursor_id, call, wid, x, y, undrawn);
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
    /// Pin and move the agent-cursor overlay only when an overlay is available
    /// and the call carries a non-empty cursor key (`DesktopMode::Foreground`
    /// returns an empty key so no overlay cursor is drawn or recorded).
    fn move_overlay_cursor(&self, cursor_id: &str, wid: u32, screen_x: f64, screen_y: f64) {
        if !should_update_overlay(self.state.cursor_overlay_available, cursor_id) {
            return;
        }
        crate::cursor::overlay::send_command(
            cursor_id.to_owned(),
            cursor_overlay::OverlayCommand::PinAbove(u64::from(wid)),
        );
        crate::cursor::overlay::animate_cursor_to(cursor_id.to_owned(), screen_x, screen_y, None);
        self.state
            .cursor_registry
            .update_position(cursor_id, screen_x, screen_y);
    }

    /// `delivery_mode:"foreground"` with a window target: move the real
    /// pointer to the window point so the app sees a hover, after confirming
    /// the target window is still uncovered at that screen point (since this
    /// path does not front the window).
    async fn hover_with_real_pointer(
        &self,
        call: &cua_driver_core::call::Call,
        pid: i32,
        wid: u32,
        window_point: (f64, f64),
        screen_point: (f64, f64),
        cursor_id: &str,
    ) -> ToolResult {
        let (x, y) = window_point;
        let (screen_x, screen_y) = screen_point;
        let moved = spawn_blocking(move || {
            deliver_real_pointer_hover(
                pid,
                wid,
                (screen_x, screen_y),
                || crate::windows::window_covering(wid, screen_x, screen_y),
                |by| {
                    u32::try_from(by.id)
                        .ok()
                        .and_then(crate::windows::describe_window)
                        .map(|w| w.app_name)
                        .filter(|name| !name.is_empty())
                },
                || crate::input::mouse::move_cursor_desktop(screen_x, screen_y),
            )
        })
        .await;
        match moved {
            Ok(RealPointerHoverOutcome::Moved) => {}
            Ok(RealPointerHoverOutcome::Refused(refusal)) => return *refusal,
            Ok(RealPointerHoverOutcome::Failed(error)) => {
                return ToolResult::error(format!("desktop pointer move failed: {error}"))
            }
            Err(error) => {
                return ToolResult::error(format!("desktop pointer task failed: {error}"))
            }
        }
        self.move_overlay_cursor(cursor_id, wid, screen_x, screen_y);
        let inactive = if crate::apps::frontmost_pid() == Some(pid) {
            String::new()
        } else {
            spawn_blocking(move || inactive_app_under_point(screen_x, screen_y))
                .await
                .ok()
                .flatten()
                .map(|app| inactive_app_note(&app))
                .unwrap_or_default()
        };
        let undrawn = undrawn_overlay_note(self.state.cursor_overlay_available);
        ToolResult::text(format!(
            "Moved the real pointer over window {wid} at ({x:.0}, {y:.0}) (screen point \
             {screen_x:.0}, {screen_y:.0}). The app sees a hover now: hover-only controls \
             appear and tooltips show after about a second, so call get_window_state to read \
             them. The pointer stays there until you move it.{inactive}{undrawn}"
        ))
        .with_action_record(ActionExecutionRecord::cursor_move(
            ActionTransport::MacosCgEventHid,
            call,
        ))
    }
}

const UNDRAWN_OVERLAY_NOTE: &str =
    " The agent cursor overlay is unavailable here, so none was drawn.";

fn undrawn_overlay_note(overlay: bool) -> &'static str {
    if overlay {
        ""
    } else {
        UNDRAWN_OVERLAY_NOTE
    }
}

fn should_update_overlay(overlay: bool, cursor_id: &str) -> bool {
    overlay && !cursor_id.is_empty()
}

enum RealPointerHoverOutcome {
    Moved,
    Refused(Box<ToolResult>),
    Failed(anyhow::Error),
}

/// Check occlusion on the blocking worker and invoke `move_pointer` only when
/// the target window is `Cover::Uncovered`.
fn deliver_real_pointer_hover(
    pid: i32,
    wid: u32,
    screen_point: (f64, f64),
    check_cover: impl FnOnce() -> Cover,
    describe_cover: impl FnOnce(Window) -> Option<String>,
    move_pointer: impl FnOnce() -> anyhow::Result<()>,
) -> RealPointerHoverOutcome {
    let cover = check_cover();
    let covering_app = match cover {
        Cover::Covered(by) => describe_cover(by),
        _ => None,
    };
    if let Some(refusal) =
        hover_cover_refusal(pid, wid, screen_point, cover, covering_app.as_deref())
    {
        return RealPointerHoverOutcome::Refused(Box::new(refusal));
    }
    match move_pointer() {
        Ok(()) => RealPointerHoverOutcome::Moved,
        Err(error) => RealPointerHoverOutcome::Failed(error),
    }
}

/// Structured refusal for a real-pointer window hover that cannot reach `wid`
/// at `(screen_x, screen_y)` without fronting it. Returns `None` only for
/// `Cover::Uncovered`.
fn hover_cover_refusal(
    pid: i32,
    wid: u32,
    (screen_x, screen_y): (f64, f64),
    cover: Cover,
    covering_app: Option<&str>,
) -> Option<ToolResult> {
    let (code, reason, hint, message, extra) = match cover {
        Cover::Uncovered => return None,
        Cover::TargetMissing => {
            let hint = format!(
                "Call list_windows for a current window_id, or call bring_to_front on window \
                 {wid} only if the user allows the window to come forward, then retry."
            );
            let message = format!(
                "hover: window {wid} (pid {pid}) is not on screen (closed, minimized, hidden, or \
                 on another Space), so the real pointer was not moved. {hint}"
            );
            (WINDOW_NOT_FOUND, "target_missing", hint, message, None)
        }
        Cover::PointOutsideTarget => {
            let hint = format!(
                "Re-read coordinates from a fresh get_window_state screenshot and aim inside \
                 window {wid}."
            );
            let message = format!(
                "hover: screen point ({screen_x:.1}, {screen_y:.1}) is outside window {wid}'s \
                 on-screen bounds, so the real pointer was not moved. {hint}"
            );
            (
                "point_outside_window",
                "point_outside_target",
                hint,
                message,
                None,
            )
        }
        Cover::Covered(by) => {
            let app = covering_app.filter(|name| !name.is_empty());
            let obstruction = match app {
                Some(app) => format!("{app} (pid {}, window {})", by.pid, by.id),
                None => format!("window {} (pid {})", by.id, by.pid),
            };
            let who = if i64::from(by.pid) == i64::from(pid) {
                format!("another window of this app ({obstruction})")
            } else {
                format!("another app's window ({obstruction})")
            };
            let hint = format!(
                "Call bring_to_front on window {wid} first only if the user allows the window to \
                 come forward, then retry."
            );
            let message = format!(
                "hover: screen point ({screen_x:.1}, {screen_y:.1}) on window {wid} is covered by \
                 {who}, so the real pointer was not moved. {hint}"
            );
            (
                "target_occluded",
                "occluded",
                hint,
                message,
                Some((by, app)),
            )
        }
    };
    let mut structured = serde_json::json!({
        "code": code,
        "reason": reason,
        "effect": "refused",
        "dispatched": false,
        "pid": pid,
        "window_id": wid,
        "target_window": wid,
        "screen_point": [screen_x, screen_y],
        "hint": hint,
    });
    if let Some((by, app)) = extra {
        structured["covering_window"] = serde_json::json!(by.id);
        structured["covering_pid"] = serde_json::json!(by.pid);
        if let Some(app) = app {
            structured["covering_app"] = serde_json::json!(app);
        }
    }
    Some(ToolResult::error(message).with_structured(structured))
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
    undrawn: &str,
) -> ToolResult {
    ToolResult::text(format!(
        "Agent cursor '{cursor_id}' moved over window {wid} at ({x:.0}, {y:.0}); the real \
         pointer did not move and the page saw no hover. {BROWSER_HOVER_NOTE}{undrawn}"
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
     tooltip, cannot be revealed without the user's pointer (delivery_mode:\"foreground\" on this \
     window target, or scope:\"desktop\") or the app in front (bring_to_front); use either only \
     if the user allows it. Look first for the same command elsewhere: a menu item, a context \
     menu, a keyboard shortcut, or help text in get_window_state.";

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
    use super::{
        deliver_real_pointer_hover, hover_cover_refusal, should_update_overlay,
        RealPointerHoverOutcome, UNDRAWN_OVERLAY_NOTE,
    };
    use cua_driver_core::{
        desktop_state::{DesktopMode, Window},
        fast_path::guard::Cover,
    };
    use std::cell::Cell;

    fn result_text(result: &cua_driver_core::protocol::ToolResult) -> String {
        serde_json::to_value(result).unwrap()["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[test]
    fn the_background_hover_note_names_both_routes_and_the_alternatives() {
        let note = super::BACKGROUND_HOVER_NOTE;
        assert!(note.contains("delivery_mode:\"foreground\""));
        assert!(note.contains("window target"));
        assert!(note.contains("scope:\"desktop\""));
        assert!(note.contains("bring_to_front"));
        assert!(note.contains("only if the user allows it"));
    }

    #[test]
    fn the_browser_hover_note_routes_to_the_browser_tools_not_the_desktop() {
        use cua_driver_core::action_record::{ActionExecutionRecord, ActionTransport};
        let call = Default::default();
        let result = super::browser_hover_result("default", &call, 659, 344.0, 450.0, "");
        let text = result_text(&result);
        assert!(text.contains("the page saw no hover"));
        assert!(text.contains("get_browser_state"));
        assert!(text.contains("browser_cdp with Input.dispatchMouseEvent (mouseMoved)"));
        assert!(text.contains("detail.next_call"));
        assert!(!text.contains("scope:\"desktop\""));
        assert!(!text.contains("overlay is unavailable"));
        assert_eq!(
            result.action_record,
            Some(ActionExecutionRecord::cursor_move(
                ActionTransport::AgentCursorOverlay,
                &call
            ))
        );

        let without_overlay =
            super::browser_hover_result("default", &call, 659, 344.0, 450.0, UNDRAWN_OVERLAY_NOTE);
        assert!(result_text(&without_overlay).ends_with(UNDRAWN_OVERLAY_NOTE));
    }

    #[test]
    fn the_inactive_app_note_names_the_route_to_a_tooltip() {
        let note = super::inactive_app_note("BenchLab");
        assert!(note.starts_with(" BenchLab is not the active app"));
        assert!(note.contains("bring_to_front"));
    }

    #[test]
    fn hover_cover_refusal_blocks_missing_outside_and_covered_and_allows_uncovered() {
        assert!(hover_cover_refusal(42, 7, (120.0, 240.0), Cover::Uncovered, None).is_none());

        let missing = hover_cover_refusal(42, 7, (120.0, 240.0), Cover::TargetMissing, None)
            .expect("TargetMissing must refuse");
        assert_eq!(missing.is_error, Some(true));
        let missing_body = missing.structured_content.as_ref().unwrap();
        assert_eq!(missing_body["code"], "window_not_found");
        assert_eq!(missing_body["reason"], "target_missing");
        assert_eq!(missing_body["effect"], "refused");
        assert_eq!(missing_body["dispatched"], false);
        assert_eq!(missing_body["window_id"], 7);
        assert_eq!(missing_body["target_window"], 7);
        assert!(result_text(&missing).contains("not on screen"));
        assert!(result_text(&missing).contains("not moved"));
        assert!(result_text(&missing).contains("bring_to_front"));

        let outside = hover_cover_refusal(42, 7, (120.0, 240.0), Cover::PointOutsideTarget, None)
            .expect("PointOutsideTarget must refuse");
        assert_eq!(outside.is_error, Some(true));
        let outside_body = outside.structured_content.as_ref().unwrap();
        assert_eq!(outside_body["code"], "point_outside_window");
        assert_eq!(outside_body["reason"], "point_outside_target");
        assert_eq!(outside_body["effect"], "refused");
        assert_eq!(outside_body["dispatched"], false);
        assert!(result_text(&outside).contains("outside window 7"));
        assert!(result_text(&outside).contains("not moved"));

        let covered_other = hover_cover_refusal(
            42,
            7,
            (120.0, 240.0),
            Cover::Covered(Window { pid: 99, id: 55 }),
            Some("Finder"),
        )
        .expect("Covered by another app must refuse");
        assert_eq!(covered_other.is_error, Some(true));
        let other_body = covered_other.structured_content.as_ref().unwrap();
        assert_eq!(other_body["code"], "target_occluded");
        assert_eq!(other_body["reason"], "occluded");
        assert_eq!(other_body["effect"], "refused");
        assert_eq!(other_body["dispatched"], false);
        assert_eq!(other_body["covering_window"], 55);
        assert_eq!(other_body["covering_pid"], 99);
        assert_eq!(other_body["covering_app"], "Finder");
        let other_text = result_text(&covered_other);
        assert!(other_text.contains("another app's window"));
        assert!(other_text.contains("Finder (pid 99, window 55)"));
        assert!(other_text.contains("not moved"));
        assert!(other_text.contains("bring_to_front"));

        let covered_same = hover_cover_refusal(
            42,
            7,
            (120.0, 240.0),
            Cover::Covered(Window { pid: 42, id: 9 }),
            Some(""),
        )
        .expect("Covered by same app must refuse");
        let same_body = covered_same.structured_content.as_ref().unwrap();
        assert_eq!(same_body["code"], "target_occluded");
        assert_eq!(same_body["covering_window"], 9);
        assert_eq!(same_body["covering_pid"], 42);
        assert!(same_body.get("covering_app").is_none());
        let same_text = result_text(&covered_same);
        assert!(same_text.contains("another window of this app"));
        assert!(same_text.contains("window 9 (pid 42)"));
        assert!(same_text.contains("bring_to_front"));
    }

    #[test]
    fn deliver_real_pointer_hover_moves_pointer_only_when_uncovered() {
        for cover in [
            Cover::TargetMissing,
            Cover::PointOutsideTarget,
            Cover::Covered(Window { pid: 99, id: 55 }),
        ] {
            let moved = Cell::new(false);
            let outcome = deliver_real_pointer_hover(
                42,
                7,
                (10.0, 20.0),
                || cover,
                |_| Some("Finder".into()),
                || {
                    moved.set(true);
                    Ok(())
                },
            );
            assert!(
                matches!(outcome, RealPointerHoverOutcome::Refused(_)),
                "cover={cover:?} must refuse"
            );
            assert!(!moved.get(), "cover={cover:?} must not move real pointer");
        }

        let moved = Cell::new(0usize);
        let described = Cell::new(false);
        let outcome = deliver_real_pointer_hover(
            42,
            7,
            (10.0, 20.0),
            || Cover::Uncovered,
            |_| {
                described.set(true);
                None
            },
            || {
                moved.set(moved.get() + 1);
                Ok(())
            },
        );
        assert!(matches!(outcome, RealPointerHoverOutcome::Moved));
        assert_eq!(moved.get(), 1);
        assert!(!described.get());

        let failed = deliver_real_pointer_hover(
            42,
            7,
            (10.0, 20.0),
            || Cover::Uncovered,
            |_| None,
            || Err(anyhow::anyhow!("input interrupted")),
        );
        assert!(matches!(failed, RealPointerHoverOutcome::Failed(_)));
    }

    #[tokio::test]
    async fn overlay_update_requires_available_overlay_and_non_empty_cursor_key() {
        use std::sync::Arc;
        assert!(should_update_overlay(true, "session-a"));
        assert!(!should_update_overlay(true, ""));
        assert!(!should_update_overlay(false, "session-a"));
        assert!(!should_update_overlay(false, ""));

        let without_overlay = super::Native {
            state: Arc::new(super::super::ToolState::new(false, true, None)),
        };
        without_overlay.move_overlay_cursor("session-a", 7, 10.0, 20.0);
        assert!(without_overlay
            .state
            .cursor_registry
            .get("session-a")
            .is_none());

        let with_overlay = super::Native {
            state: Arc::new(super::super::ToolState::new(true, true, None)),
        };
        DesktopMode::Foreground
            .scope(async {
                let call = cua_driver_core::call::Call::default();
                let key = super::super::cursor_tools::resolve_cursor_key(&call);
                assert!(key.is_empty());
                with_overlay.move_overlay_cursor(&key, 7, 10.0, 20.0);
                assert!(with_overlay.state.cursor_registry.get("").is_none());
            })
            .await;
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

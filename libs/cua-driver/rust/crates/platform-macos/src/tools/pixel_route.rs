// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Transport selection for window-addressed pixel clicks (`click`,
//! `double_click`, `right_click`) on macOS.
//!
//! The cross-platform foreground contract is that a foreground pixel click
//! moves the system pointer to the target and delivers real input there:
//! Windows uses `SetCursorPos` + `SendInput`, X11 uses an XTest warp + button,
//! and macOS desktop scope and foreground drags warp the pointer and post at the
//! HID tap. Window-scoped foreground pixel clicks follow the same model, so apps
//! that derive a click location from the hardware pointer (Tk, some Java and
//! game toolkits) receive it at the right point. Background delivery stays
//! PID-routed and never moves the pointer; a detectable pointer-reading toolkit
//! refuses with the shared `background_unavailable` contract instead of
//! reporting an unverifiable success.

use cua_driver_core::protocol::ToolResult;

use crate::input::pointer_toolkit::PointerReadingToolkit;

/// Transport for a pixel click once any background AX hit-test backend has
/// declined (or was not eligible).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PixelClickRoute {
    /// Explicit foreground rung with an exact window: activate that window,
    /// move the hardware pointer to the mapped global point, and post through
    /// the global HID event tap. The pointer stays at the target.
    ForegroundHid,
    /// Background delivery routed to the target pid. The hardware pointer is
    /// never moved, so the result stays "not driver-verified".
    BackgroundPid,
    /// Background left click on a GTK 3 (Quartz) app: hold the app
    /// AppKit-active with the activation event, then post NSEvent-built
    /// mouse events to the pid. The pointer is never moved and the app is
    /// never raised (`input::appkit_activation`).
    BackgroundAppKitActivated,
    /// Background delivery refused: the target's toolkit reads the hardware
    /// pointer, so a PID-routed event would land wherever the pointer is.
    RefuseBackground(PointerReadingToolkit),
}

/// What kind of pointer event a route is resolved for. Only a plain left
/// click has an AppKit-activated route; GDK activates itself on any other
/// press, so those keep the refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PointerGesture {
    LeftClick,
    Other,
}

/// Pure route decision. `effective_foreground` is the requested foreground
/// rung; it only selects the HID route with an exact window, because the HID
/// tap has no pid addressing.
pub(crate) fn pixel_click_route(
    effective_foreground: bool,
    has_window: bool,
    toolkit: Option<PointerReadingToolkit>,
    gesture: PointerGesture,
) -> PixelClickRoute {
    if effective_foreground && has_window {
        return PixelClickRoute::ForegroundHid;
    }
    match toolkit {
        Some(PointerReadingToolkit::GdkQuartz)
            if has_window && gesture == PointerGesture::LeftClick =>
        {
            PixelClickRoute::BackgroundAppKitActivated
        }
        Some(toolkit) if has_window => PixelClickRoute::RefuseBackground(toolkit),
        _ => PixelClickRoute::BackgroundPid,
    }
}

/// Resolve the route for a live target, probing the toolkit only for
/// window-addressed background clicks. Returns the structured refusal when
/// background delivery cannot reach the target.
pub(crate) async fn resolve(
    pid: i32,
    effective_foreground: bool,
    window_id: Option<u32>,
    event_kind: &str,
    gesture: PointerGesture,
) -> Result<PixelClickRoute, ToolResult> {
    let has_window = window_id.is_some();
    let toolkit = if !effective_foreground && has_window {
        tokio::task::spawn_blocking(move || crate::input::pointer_toolkit::detect(pid))
            .await
            .ok()
            .flatten()
    } else {
        None
    };
    match pixel_click_route(effective_foreground, has_window, toolkit, gesture) {
        PixelClickRoute::RefuseBackground(toolkit) => {
            Err(pointer_reading_background_refusal(pid, toolkit, event_kind))
        }
        route => Ok(route),
    }
}

/// The working background route for LibreOffice, which ignores pointer events
/// but takes keys posted to its window. Stated honestly: it covers cell
/// navigation, entry and menu commands, not free-form pointer gestures.
const VCL_KEYBOARD_ROUTE: &str = "LibreOffice takes keys posted to its window in the \
    background: pass window_id, go to a Calc cell through the Name Box (hotkey cmd+shift+f5, \
    type_text the address such as $Sheet1.E2 or E2, then press_key return), type_text the \
    value, and use \\t / \\n to move to the next cell (or set_value on a Calc cell from \
    get_window_state, which does this and reads the cell back); run menu commands with \
    invoke_menu. There is no keyboard route for free-form pointer gestures such as drawing, \
    resizing or dragging; those need delivery_mode:\"foreground\", which only the caller can \
    choose and which the driver never applies on its own.";

/// Suggestion text for a toolkit refusal that has a background route.
const VCL_SUGGESTION: &str = "Do not retry the pixel click. Use the keyboard route: pass \
    window_id, hotkey cmd+shift+f5 to focus the Name Box, type_text the cell address, press_key \
    return, then type_text the value (\\t next cell, \\n next row). Example: hotkey \
    cmd+shift+f5, type_text \"$Sheet1.E2\", press_key return, type_text \"42\\n\". Use \
    delivery_mode:\"foreground\" only if the task allows it and needs a pointer gesture.";

pub(crate) fn pointer_reading_background_refusal(
    pid: i32,
    toolkit: PointerReadingToolkit,
    event_kind: &str,
) -> ToolResult {
    let name = toolkit.name();
    let why = toolkit.why();
    let (message, reason, suggestion) = match toolkit {
        PointerReadingToolkit::Vcl => (
            format!(
                "Background pixel click is not available for pid {pid}: its {name} toolkit \
                 {why}. Background route that works: {VCL_KEYBOARD_ROUTE}"
            ),
            "the target toolkit ignores background PID-routed mouse events; use keyboard \
             input to its window, or foreground only if the caller allows a pointer gesture.",
            VCL_SUGGESTION,
        ),
        _ => (
            format!(
                "Background pixel click is not available for pid {pid}: its {name} toolkit \
                 {why}. Retry this action with delivery_mode:\"foreground\"; Cua \
                 Driver will activate the window, move the pointer to the target, and click."
            ),
            match toolkit {
                PointerReadingToolkit::Tk => {
                    "the target toolkit reads the hardware pointer position, which background \
                     PID-routed events cannot move; retry with delivery_mode:\"foreground\"."
                }
                _ => {
                    "the target toolkit activates its app on a background press other than a \
                     left click; use a left click, keys, or retry with \
                     delivery_mode:\"foreground\"."
                }
            },
            cua_driver_core::delivery::FOREGROUND_RETRY_SUGGESTION,
        ),
    };
    cua_driver_core::delivery::background_unavailable_result_with_suggestion(
        message,
        "background_unavailable",
        reason,
        serde_json::json!({
            "event_kind": event_kind,
            "reason": "pointer_reading_toolkit",
            "toolkit": name,
        }),
        suggestion,
    )
}

/// Human-readable delivery note appended to a successful pixel click result.
pub(crate) fn delivery_note(route: PixelClickRoute) -> &'static str {
    match route {
        PixelClickRoute::ForegroundHid => {
            "foreground: exact window activated, hardware pointer moved to the target, \
             HID event tap; not driver-verified — confirm via screenshot"
        }
        PixelClickRoute::BackgroundAppKitActivated => {
            "background: the app was told it is active through the AppKit activation event \
             (not raised; the user's window keeps focus) and the click was posted to the pid as \
             NSEvent-built mouse events; the first click after activation can only make its \
             window key, and GTK may show the effect only after the next input; not \
             driver-verified — confirm via screenshot"
        }
        _ => {
            "background CGEvent routed to the pid; the hardware pointer was not moved, \
             so apps that read the pointer position may not receive it at the target; \
             not driver-verified — confirm via screenshot and retry with \
             delivery_mode:\"foreground\" if nothing changed"
        }
    }
}

/// Legacy `path` label consumed by the action-truth normalizer:
/// `cgevent_fg` maps to the HID transport with foreground delivery and
/// `cgevent` to the PID transport with background delivery.
pub(crate) fn path_label(route: PixelClickRoute) -> &'static str {
    match route {
        PixelClickRoute::ForegroundHid => "cgevent_fg",
        PixelClickRoute::BackgroundAppKitActivated => "appkit_activated",
        _ => "cgevent",
    }
}

/// Structured error for a foreground HID click whose exact-window activation
/// or dispatch failed. No input reaches another window in that case.
pub(crate) fn foreground_unavailable(action: &str, window_id: u32, cause: &str) -> ToolResult {
    ToolResult::error(format!(
        "{action} failed: foreground HID delivery to window {window_id} was not possible: \
         {cause}"
    ))
    .with_structured(serde_json::json!({ "code": "foreground_unavailable" }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// D-MAC-6: a foreground window pixel click must use the HID tap with a
    /// real pointer move (Tk reads the hardware pointer), background clicks
    /// keep PID routing, and a known pointer-reading toolkit refuses
    /// background delivery instead of reporting an unverifiable success.
    #[test]
    fn pixel_click_route_moves_pointer_only_for_foreground_and_refuses_tk_background() {
        let tk = Some(PointerReadingToolkit::Tk);
        assert_eq!(
            pixel_click_route(true, true, None, PointerGesture::LeftClick),
            PixelClickRoute::ForegroundHid
        );
        assert_eq!(
            pixel_click_route(true, true, tk, PointerGesture::LeftClick),
            PixelClickRoute::ForegroundHid,
            "foreground delivery moves the pointer, so Tk is supported"
        );
        assert_eq!(
            pixel_click_route(false, true, None, PointerGesture::LeftClick),
            PixelClickRoute::BackgroundPid
        );
        assert_eq!(
            pixel_click_route(false, true, tk, PointerGesture::LeftClick),
            PixelClickRoute::RefuseBackground(PointerReadingToolkit::Tk)
        );
        assert_eq!(
            pixel_click_route(false, false, tk, PointerGesture::LeftClick),
            PixelClickRoute::BackgroundPid,
            "legacy window-less pid clicks keep their established route"
        );
        assert_eq!(
            pixel_click_route(true, false, None, PointerGesture::LeftClick),
            PixelClickRoute::BackgroundPid,
            "foreground without an exact window cannot use the unaddressed HID tap"
        );
    }

    #[test]
    fn route_labels_say_what_actually_happened() {
        assert_eq!(path_label(PixelClickRoute::ForegroundHid), "cgevent_fg");
        assert_eq!(path_label(PixelClickRoute::BackgroundPid), "cgevent");
        assert!(delivery_note(PixelClickRoute::ForegroundHid).contains("hardware pointer moved"));
        assert!(delivery_note(PixelClickRoute::BackgroundPid).contains("pointer was not moved"));
    }

    #[test]
    fn pointer_reading_refusal_uses_the_shared_background_unavailable_contract() {
        let result =
            pointer_reading_background_refusal(42, PointerReadingToolkit::Tk, "mouse_click");
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], "background_unavailable");
        assert_eq!(structured["reason"], "pointer_reading_toolkit");
        assert_eq!(structured["toolkit"], "tk");
        assert_eq!(structured["event_kind"], "mouse_click");
        assert_eq!(structured["escalation"]["recommended"], "foreground");
    }

    #[test]
    fn libreoffice_background_clicks_are_refused_with_the_foreground_route() {
        assert_eq!(
            pixel_click_route(
                false,
                true,
                Some(PointerReadingToolkit::Vcl),
                PointerGesture::LeftClick
            ),
            PixelClickRoute::RefuseBackground(PointerReadingToolkit::Vcl)
        );
        let result =
            pointer_reading_background_refusal(42, PointerReadingToolkit::Vcl, "mouse_click");
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], "background_unavailable");
        assert_eq!(structured["toolkit"], "libreoffice-vcl");
        assert_eq!(structured["reason"], "pointer_reading_toolkit");
        assert_eq!(structured["event_kind"], "mouse_click");
        assert_eq!(structured["escalation"]["recommended"], "foreground");
    }

    #[test]
    fn libreoffice_refusal_names_the_keyboard_route_not_only_foreground() {
        let result =
            pointer_reading_background_refusal(42, PointerReadingToolkit::Vcl, "mouse_click");
        assert_eq!(result.is_error, Some(true));
        let text = format!("{:?}", result.content);
        for needle in [
            "Name Box",
            "cmd+shift+f5",
            "type_text",
            "press_key",
            "$Sheet1.E2",
            "invoke_menu",
        ] {
            assert!(text.contains(needle), "message lacks {needle}: {text}");
        }
        assert!(text.contains("no keyboard route for free-form pointer gestures"));
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], "background_unavailable");
        let suggestion = structured["suggestion"].as_str().expect("suggestion");
        assert!(suggestion.contains("Name Box"));
        assert!(suggestion.starts_with("Do not retry the pixel click"));
        assert_ne!(
            suggestion,
            cua_driver_core::delivery::FOREGROUND_RETRY_SUGGESTION
        );
    }

    #[test]
    fn tk_and_gtk_refusals_keep_the_foreground_retry_suggestion() {
        for toolkit in [PointerReadingToolkit::Tk, PointerReadingToolkit::GdkQuartz] {
            let structured = pointer_reading_background_refusal(42, toolkit, "mouse_click")
                .structured_content
                .expect("structured refusal");
            assert_eq!(structured["code"], "background_unavailable");
            assert_eq!(
                structured["suggestion"],
                cua_driver_core::delivery::FOREGROUND_RETRY_SUGGESTION
            );
        }
    }

    #[test]
    fn gtk_left_clicks_take_the_activation_route_and_other_presses_refuse() {
        let gdk = Some(PointerReadingToolkit::GdkQuartz);
        assert_eq!(
            pixel_click_route(false, true, gdk, PointerGesture::LeftClick),
            PixelClickRoute::BackgroundAppKitActivated
        );
        assert_eq!(
            pixel_click_route(false, true, gdk, PointerGesture::Other),
            PixelClickRoute::RefuseBackground(PointerReadingToolkit::GdkQuartz)
        );
        assert_eq!(
            pixel_click_route(true, true, gdk, PointerGesture::LeftClick),
            PixelClickRoute::ForegroundHid
        );
        assert_eq!(
            pixel_click_route(
                false,
                true,
                Some(PointerReadingToolkit::Vcl),
                PointerGesture::LeftClick
            ),
            PixelClickRoute::RefuseBackground(PointerReadingToolkit::Vcl),
            "only GDK has an activation route"
        );
        assert_eq!(
            path_label(PixelClickRoute::BackgroundAppKitActivated),
            "appkit_activated"
        );
    }

    #[test]
    fn foreground_failure_is_structured() {
        let result = foreground_unavailable("click", 7, "window never focused");
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            result.structured_content.expect("structured")["code"],
            "foreground_unavailable"
        );
    }
}

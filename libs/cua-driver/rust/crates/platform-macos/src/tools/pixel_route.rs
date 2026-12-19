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
    /// AWT accepts native mouse events without the Chromium activation primer.
    BackgroundJavaAwt,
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
    (toolkit, java_awt): (Option<PointerReadingToolkit>, bool),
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
        None if has_window && java_awt => PixelClickRoute::BackgroundJavaAwt,
        _ => PixelClickRoute::BackgroundPid,
    }
}

/// Refuse window chrome that can activate an app even when its click is PID-routed.
pub(crate) async fn refuse_background_title_bar(
    pid: i32,
    window_id: u32,
    x: f64,
    y: f64,
) -> Option<ToolResult> {
    let in_title_bar = tokio::task::spawn_blocking(move || unsafe {
        use crate::ax::bindings::{
            ax_get_window_id, copy_ax_windows_including, copy_element_attr, element_screen_rect,
            AXUIElementCreateApplication, AXUIElementSetMessagingTimeout,
        };
        use core_foundation::base::CFRelease;
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return false;
        }
        AXUIElementSetMessagingTimeout(app, 0.25);
        let windows = copy_ax_windows_including(app, pid, window_id);
        CFRelease(app as _);
        let mut hit = false;
        for window in windows {
            if ax_get_window_id(window) == Some(window_id) {
                if let Some([wx, wy, width, height]) = element_screen_rect(window) {
                    let mut bottom = wy;
                    for attribute in ["AXCloseButton", "AXMinimizeButton", "AXZoomButton"] {
                        if let Some(button) = copy_element_attr(window, attribute) {
                            if let Some([_, by, _, bh]) = element_screen_rect(button) {
                                let top_margin = by - wy;
                                if top_margin >= 0.0 && bh > 0.0 {
                                    bottom = bottom.max(by + bh + top_margin);
                                }
                            }
                            CFRelease(button as _);
                        }
                    }
                    hit = x >= wx && x < wx + width && y >= wy && y < bottom.min(wy + height);
                }
            }
            CFRelease(window as _);
        }
        hit
    })
    .await
    .unwrap_or(false);
    in_title_bar.then(|| ToolResult::error(
        "Background clicks on a window title bar can bring its app forward, so nothing was clicked. Use get_window_state and the control's element_token, or a point inside the window content."
    ).with_structured(serde_json::json!({
        "code": "background_title_bar", "effect": "refused", "delivered": false,
        "pid": pid, "window_id": window_id
    })))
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
        tokio::task::spawn_blocking(move || crate::input::pointer_toolkit::detect_for_click(pid))
            .await
            .unwrap_or_default()
    } else {
        (None, false)
    };
    match pixel_click_route(effective_foreground, has_window, toolkit, gesture) {
        PixelClickRoute::RefuseBackground(toolkit) => {
            Err(pointer_reading_background_refusal(pid, toolkit, event_kind))
        }
        route => Ok(route),
    }
}

pub(crate) fn pointer_reading_background_refusal(
    pid: i32,
    toolkit: PointerReadingToolkit,
    event_kind: &str,
) -> ToolResult {
    let name = toolkit.name();
    let why = toolkit.why();
    cua_driver_core::delivery::background_unavailable_result(
        format!(
            "Background pixel click is not available for pid {pid}: its {name} toolkit \
             {why}. Retry this action with delivery_mode:\"foreground\"; Cua \
             Driver will activate the window, move the pointer to the target, and click."
        ),
        "background_unavailable",
        match toolkit {
            PointerReadingToolkit::Tk => {
                "the target toolkit reads the hardware pointer position, which background \
                 PID-routed events cannot move; retry with delivery_mode:\"foreground\"."
            }
            PointerReadingToolkit::Vcl => {
                "the target toolkit ignores background PID-routed mouse events; retry with \
                 delivery_mode:\"foreground\"."
            }
            PointerReadingToolkit::GdkQuartz => {
                "the target toolkit activates its app on a background press other than a left \
                 click; use a left click, keys, or retry with delivery_mode:\"foreground\"."
            }
        },
        serde_json::json!({
            "event_kind": event_kind,
            "reason": "pointer_reading_toolkit",
            "toolkit": name,
        }),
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
            pixel_click_route(true, true, (None, false), PointerGesture::LeftClick),
            PixelClickRoute::ForegroundHid
        );
        assert_eq!(
            pixel_click_route(true, true, (tk, false), PointerGesture::LeftClick),
            PixelClickRoute::ForegroundHid,
            "foreground delivery moves the pointer, so Tk is supported"
        );
        assert_eq!(
            pixel_click_route(false, true, (None, false), PointerGesture::LeftClick),
            PixelClickRoute::BackgroundPid
        );
        assert_eq!(
            pixel_click_route(false, true, (tk, false), PointerGesture::LeftClick),
            PixelClickRoute::RefuseBackground(PointerReadingToolkit::Tk)
        );
        assert_eq!(
            pixel_click_route(false, false, (tk, false), PointerGesture::LeftClick),
            PixelClickRoute::BackgroundPid,
            "legacy window-less pid clicks keep their established route"
        );
        assert_eq!(
            pixel_click_route(true, false, (None, false), PointerGesture::LeftClick),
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
                (Some(PointerReadingToolkit::Vcl), false),
                PointerGesture::LeftClick
            ),
            PixelClickRoute::RefuseBackground(PointerReadingToolkit::Vcl)
        );
        let result =
            pointer_reading_background_refusal(42, PointerReadingToolkit::Vcl, "mouse_click");
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], "background_unavailable");
        assert_eq!(structured["toolkit"], "libreoffice-vcl");
        assert_eq!(structured["escalation"]["recommended"], "foreground");
    }

    #[test]
    fn awt_changes_only_window_addressed_background_pid_clicks() {
        let awt = (None, true);
        for gesture in [PointerGesture::LeftClick, PointerGesture::Other] {
            assert_eq!(
                pixel_click_route(false, true, awt, gesture),
                PixelClickRoute::BackgroundJavaAwt
            );
            assert_eq!(
                pixel_click_route(true, true, awt, gesture),
                PixelClickRoute::ForegroundHid
            );
            assert_eq!(
                pixel_click_route(false, false, awt, gesture),
                PixelClickRoute::BackgroundPid
            );
            assert_eq!(
                pixel_click_route(
                    false,
                    true,
                    (Some(PointerReadingToolkit::Tk), true),
                    gesture
                ),
                PixelClickRoute::RefuseBackground(PointerReadingToolkit::Tk)
            );
        }
    }

    #[test]
    fn gtk_left_clicks_take_the_activation_route_and_other_presses_refuse() {
        let gdk = Some(PointerReadingToolkit::GdkQuartz);
        assert_eq!(
            pixel_click_route(false, true, (gdk, false), PointerGesture::LeftClick),
            PixelClickRoute::BackgroundAppKitActivated
        );
        assert_eq!(
            pixel_click_route(false, true, (gdk, false), PointerGesture::Other),
            PixelClickRoute::RefuseBackground(PointerReadingToolkit::GdkQuartz)
        );
        assert_eq!(
            pixel_click_route(true, true, (gdk, false), PointerGesture::LeftClick),
            PixelClickRoute::ForegroundHid
        );
        assert_eq!(
            pixel_click_route(
                false,
                true,
                (Some(PointerReadingToolkit::Vcl), false),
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

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What lies over the point a pointer action names, from the window list.

use crate::windows::{on_screen_descriptions, OnScreenWindows, WindowDescription};
use cua_driver_core::{
    desktop_pointer::{self, WindowUnderPoint},
    os_backend::{Cover, Event, InputFault, Refusal},
};

/// Topmost ordinary (layer 0, on-screen) window containing the desktop point
/// `(x, y)` in screen points, skipping the driver's own windows (the cursor
/// overlay). `windows` is front to back.
fn find_window_under_point(
    windows: &[WindowDescription],
    own_pid: i32,
    x: f64,
    y: f64,
) -> Option<&WindowDescription> {
    windows.iter().find(|w| {
        let b = &w.bounds;
        w.layer == 0
            && w.is_on_screen
            && w.pid != own_pid
            && x >= b.x
            && x < b.x + b.width
            && y >= b.y
            && y < b.y + b.height
    })
}

fn window_under_point(
    windows: &[WindowDescription],
    (x, y): (f64, f64),
) -> Option<WindowUnderPoint> {
    let window = find_window_under_point(windows, std::process::id() as i32, x, y)?;
    Some(WindowUnderPoint {
        pid: window.pid,
        window_id: u64::from(window.window_id),
        app_name: window.app_name.clone(),
        chromium: crate::apps::bundle_id_for_pid(window.pid)
            .is_some_and(|bundle| super::text::is_chromium_identity(&bundle)),
    })
}

/// [`desktop_pointer::check`] with the captured all-layer on-screen window
/// list, so the caller can reuse it immediately for prompt protection with no
/// intervening sleep, warp, or event dispatch.
pub(crate) async fn check(
    tool: &'static str,
    call: &cua_driver_core::call::Call,
    points: Vec<(f64, f64)>,
) -> Result<Option<Vec<WindowDescription>>, Refusal> {
    desktop_pointer::check(
        tool,
        points,
        call.delivery,
        crate::apps::frontmost_pid,
        on_screen_descriptions,
        |windows, point| window_under_point(windows, point),
    )
    .await
}

/// Refuse a background pointer press at screen point `(x, y)` of `window_id`
/// when a popup or menu of the same app covers that point (issue #4242). The
/// press is routed to `window_id` by number, so it would land on the window
/// under the popup the caller sees. Foreground delivery is not checked: it
/// goes through the HID tap and hits the surface on top.
///
/// Reuses or populates a request-scoped on-screen snapshot so subsequent
/// pre-action checks avoid repeating `CGWindowListCopyWindowInfo`.
pub(crate) async fn refuse_point_under_own_popup(
    pid: i32,
    window_id: u32,
    x: f64,
    y: f64,
    mut windows: OnScreenWindows,
) -> Result<OnScreenWindows, Refusal> {
    let (cover, windows) = tokio::task::spawn_blocking(move || {
        let cover = if let Some(slice) = windows.as_deref() {
            crate::windows::same_app_surface_over_in(slice, pid, window_id, x, y)
        } else {
            match crate::windows::same_app_surface_over_targeted(pid, window_id, x, y) {
                crate::windows::TargetedPopupCheck::Clear => None,
                crate::windows::TargetedPopupCheck::Covered(cover) => Some(cover),
                crate::windows::TargetedPopupCheck::FallbackRequired => {
                    crate::windows::same_app_surface_over_in(
                        windows.get_or_capture(),
                        pid,
                        window_id,
                        x,
                        y,
                    )
                }
            }
        };
        (cover, windows)
    })
    .await
    .unwrap_or_else(|_| (None, OnScreenWindows::default()));
    let Some(cover) = cover else {
        return Ok(windows);
    };
    // The popup's own id may resolve to no AXWindow; name the window whose
    // tree holds its items (#7672).
    let host = crate::ax::popup_host::popup_host_window_bounded(pid, cover.window_id).await;
    Err(own_popup_refusal(window_id, (x, y), &cover, host))
}

fn own_popup_refusal(
    window_id: u32,
    screen: (f64, f64),
    cover: &WindowDescription,
    host: Option<u32>,
) -> Refusal {
    let bounds = &cover.bounds;
    InputFault::Occluded {
        event: Event::Click,
        window: window_id.into(),
        pid: Some(cover.pid as u32),
        screen,
        same_app: true,
        by: Cover {
            window: cover.window_id.into(),
            pid: Some(cover.pid as u32),
            app: None,
            title: None,
            layer: Some(cover.layer),
            bounds: Some([bounds.x, bounds.y, bounds.width, bounds.height]),
            host: host.map(u64::from),
        },
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_window_under_point_picks_frontmost_layer0_excluding_own_pid() {
        let win = |id, pid, layer, is_on_screen, x| WindowDescription {
            window_id: id,
            pid,
            app_name: format!("App{id}"),
            title: String::new(),
            bounds: crate::windows::WindowBounds {
                x,
                y: 0.0,
                width: 200.0,
                height: 200.0,
            },
            layer,
            is_on_screen,
            alpha: 1.0,
        };
        let windows = [
            win(1, 10, 0, true, 0.0),   // own daemon window
            win(2, 20, 101, true, 0.0), // non-layer-0 menu
            win(3, 20, 0, false, 0.0),  // off-screen
            win(4, 30, 0, true, 0.0),   // frontmost visible layer-0
            win(5, 40, 0, true, 0.0),   // behind window 4
            win(6, 50, 0, true, 300.0), // separate window on right
        ];
        assert_eq!(
            find_window_under_point(&windows, 10, 50.0, 50.0).map(|w| w.window_id),
            Some(4)
        );
        assert_eq!(
            find_window_under_point(&windows, 10, 350.0, 50.0).map(|w| w.window_id),
            Some(6)
        );
        assert!(find_window_under_point(&windows, 10, 250.0, 50.0).is_none());
    }

    /// #7672: the hint names the window whose tree holds the popup's items,
    /// not the popup's own id, which resolves to an empty tree.
    #[test]
    fn the_hint_names_the_window_whose_tree_holds_the_popup() {
        let menu = WindowDescription {
            window_id: 501,
            pid: 11,
            app_name: "App".into(),
            title: String::new(),
            bounds: crate::windows::WindowBounds {
                x: 300.,
                y: 200.,
                width: 240.,
                height: 400.,
            },
            layer: 101,
            is_on_screen: true,
            alpha: 1.0,
        };
        for (host, read) in [(Some(77), 77), (None, 501)] {
            let refusal = own_popup_refusal(77, (400., 300.), &menu, host);
            assert_eq!(refusal.code().as_deref(), Some("target_occluded"));
            let text = refusal.to_string();
            assert!(
                text.contains(&format!("get_window_state with window_id {read},")),
                "{text}"
            );
        }
    }
}

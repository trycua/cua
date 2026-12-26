// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The macOS window list under [`cua_driver_core::desktop_pointer`].

use crate::windows::{on_screen_descriptions, WindowDescription};
use cua_driver_core::{
    desktop_pointer::{self, WindowUnderPoint},
    protocol::ToolResult,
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
            .is_some_and(|bundle| super::type_text::is_chromium_identity(&bundle)),
    })
}

pub(crate) async fn check(
    tool: &'static str,
    call: &cua_driver_core::call::Call,
    points: Vec<(f64, f64)>,
) -> Option<ToolResult> {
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

/// Like [`check`], returning the captured all-layer on-screen window list when
/// admitted so the caller can reuse it immediately for prompt protection with
/// no intervening sleep, warp, or event dispatch.
pub(crate) async fn check_keeping_windows(
    tool: &'static str,
    call: &cua_driver_core::call::Call,
    points: Vec<(f64, f64)>,
) -> Result<Option<Vec<WindowDescription>>, ToolResult> {
    desktop_pointer::check_keeping_windows(
        tool,
        points,
        call.delivery,
        crate::apps::frontmost_pid,
        on_screen_descriptions,
        |windows, point| window_under_point(windows, point),
    )
    .await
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
}

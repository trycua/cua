// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What lies over the point a pointer action names, from the window list.

use crate::windows::{on_screen_descriptions, OnScreenWindows, WindowDescription};
use cua_driver_core::{
    action_record::EscalationKind,
    desktop_pointer::{self, WindowUnderPoint},
    os_backend::{Refusal, RefusalCode},
};

/// The topmost ordinary window at a screen point, the driver's own left out. `windows` is front to
/// back.
pub(super) fn find_window_under_point(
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

/// [`desktop_pointer::check`] with the captured on-screen window list, which the caller can reuse.
pub(crate) async fn check(
    tool: &'static str,
    call: &cua_driver_core::command::Call,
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

/// Refuse a background press at a point that a popup of the same app covers (#4242): it is routed
/// by window number and would land under the popup.
pub(crate) async fn refuse_point_under_own_popup(
    pid: i32,
    window_id: u32,
    x: f64,
    y: f64,
    mut windows: OnScreenWindows,
) -> Result<OnScreenWindows, Refusal> {
    let (cover, windows) = tokio::task::spawn_blocking(move || {
        windows.clear_if_stale_for_snapshot(cua_driver_core::desktop_state::desktop().snapshot());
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
    Err(own_popup_refusal(window_id, &cover, host))
}

fn own_popup_refusal(window_id: u32, cover: &WindowDescription, host: Option<u32>) -> Refusal {
    let popup = cover.window_id;
    let named = match host {
        Some(host) => format!(", whose items window {host} lists"),
        None => String::new(),
    };
    Refusal::new(
        RefusalCode::TargetOccluded,
        format!("popup window {popup} of the same app lies over the point{named}"),
    )
    .reason("same_app_popup")
    .escalate(EscalationKind::RetryWithForegroundDelivery)
    .target(cover.pid as u32, u64::from(window_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::fixture;

    #[test]
    fn find_window_under_point_picks_frontmost_layer0_excluding_own_pid() {
        let left = [0.0, 0.0, 200.0, 200.0];
        let hidden = WindowDescription {
            is_on_screen: false,
            ..fixture(3, 20, 0, left)
        };
        let windows = [
            fixture(1, 10, 0, left),
            fixture(2, 20, 101, left),
            hidden,
            fixture(4, 30, 0, left),
            fixture(5, 40, 0, left),
            fixture(6, 50, 0, [300.0, 0.0, 200.0, 200.0]),
        ];
        let at = |x| find_window_under_point(&windows, 10, x, 50.0).map(|window| window.window_id);
        assert_eq!((at(50.0), at(350.0), at(250.0)), (Some(4), Some(6), None));
    }

    /// #7672: the hint names the window whose tree holds the popup's items,
    /// not the popup's own id, which resolves to an empty tree.
    #[test]
    fn a_covering_popup_names_the_window_whose_tree_holds_it() {
        let menu = fixture(501, 11, 101, [300.0, 200.0, 240.0, 400.0]);
        let hosted = own_popup_refusal(77, &menu, Some(77));
        assert!(hosted.is(RefusalCode::TargetOccluded));
        assert!(hosted.to_string().contains("window 77 lists"), "{hosted}");
        let alone = own_popup_refusal(77, &menu, None).to_string();
        assert!(alone.contains("501") && !alone.contains("lists"), "{alone}");
    }
}

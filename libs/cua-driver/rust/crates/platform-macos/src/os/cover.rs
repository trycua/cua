// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What lies over the point a pointer action names, from the window list.

use super::px_frame;
use crate::{
    input::ax_actions::wait_for_ax,
    windows::{self, on_screen_descriptions, Cover, OnScreenWindows, WindowDescription},
};
use cua_driver_core::{
    action_record::EscalationKind,
    desktop_pointer::{self, WindowUnderPoint},
    desktop_state::{spawn_blocking, Window},
    os::{PixelPoint, Refusal, RefusalCode},
    security_prompt::PromptInput,
};
use std::time::{Duration, Instant};

/// How long a window that was brought forward may take to come over the point,
/// also with a switch to its Space.
const RAISE_SETTLE: Duration = Duration::from_secs(1);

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

/// Wait until a real press at `point` reaches `window`. Its app orders it to
/// the front in a run-loop turn of its own, after it reports the focus, and a
/// press sent before that goes to the window still on top. `raise` asks once
/// more. A window that stays covered is refused.
pub(super) fn await_reachable(
    prompt: PromptInput,
    (pid, window): (i32, u32),
    point: (f64, f64),
    raise: impl FnOnce(),
) -> Result<(), Refusal> {
    let reaches = || windows::press_cover(pid, window, point.0, point.1) == Cover::Uncovered;
    if reaches() {
        return Ok(());
    }
    // A security prompt over the point keeps its own refusal.
    crate::security_prompt::refuse_point(prompt, point.0, point.1)?;
    if raised_within(RAISE_SETTLE, reaches, raise) {
        return Ok(());
    }
    refuse_unreachable((pid, window), point)
}

fn raised_within(cap: Duration, reaches: impl Fn() -> bool, raise: impl FnOnce()) -> bool {
    raise();
    wait_for_ax(Instant::now() + cap, || reaches().then_some(())).is_some()
}

/// Refuse a real press at `point` that would not reach `window` now.
pub(super) fn refuse_unreachable(
    (pid, window): (i32, u32),
    (x, y): (f64, f64),
) -> Result<(), Refusal> {
    let cover = windows::press_cover(pid, window, x, y);
    if cover == Cover::Uncovered {
        return Ok(());
    }
    let bounds = windows::window_bounds_by_id(window).ok_or_else(|| windows::gone(window))?;
    let local = (x - bounds.x, y - bounds.y);
    uncovered((pid, window, &bounds), (x, y), local, cover, app_of)
}

/// Refuse points that `window`, now at `bounds`, does not hold and none of its
/// own popups, menus, sheets or child windows shows. Foreground input there
/// would go to whatever else is on the screen, so this runs before anything
/// comes forward. What covers a point inside is known only after that. Blocks.
pub(super) fn refuse_outside_window(
    (pid, window): (i32, u32),
    bounds: &windows::WindowBounds,
    points: &[(f64, f64)],
) -> Result<(), Refusal> {
    let elsewhere = points.iter().find(|(x, y)| {
        !windows::bounds_contain_point(bounds, *x, *y)
            && windows::outside_own_surfaces(pid, window, *x, *y)
    });
    elsewhere.map_or(Ok(()), |(x, y)| {
        let local = (x - bounds.x, y - bounds.y);
        Err(px_frame::outside(window, local, bounds).target(pid as u32, u64::from(window)))
    })
}

/// [`refuse_outside_window`] off the runtime.
pub(super) async fn admit_points(
    target: (i32, u32),
    bounds: &windows::WindowBounds,
    points: Vec<(f64, f64)>,
) -> Result<(), Refusal> {
    let bounds = bounds.clone();
    spawn_blocking(move || refuse_outside_window(target, &bounds, &points))
        .await
        .map_err(Refusal::task)?
}

/// [`refuse_outside_window`] where the window is now. Blocks.
pub(super) fn refuse_outside_now(
    (pid, window): (i32, u32),
    point: (f64, f64),
) -> Result<(), Refusal> {
    let bounds = windows::window_bounds_by_id(window).ok_or_else(|| windows::gone(window))?;
    refuse_outside_window((pid, window), &bounds, &[point])
}

pub(super) fn app_of(window: Window) -> Option<String> {
    let id = u32::try_from(window.id).ok()?;
    windows::describe_window(id).map(|window| window.app_name)
}

/// Whether the real pointer reaches window `id` at `screen`. The `cover` was
/// read just now; `app_of` names the app of the window on top.
pub(super) fn uncovered(
    (pid, id, bounds): (i32, u32, &windows::WindowBounds),
    screen: (f64, f64),
    local: (f64, f64),
    cover: Cover,
    app_of: impl FnOnce(Window) -> Option<String>,
) -> Result<(), Refusal> {
    let refusal = match cover {
        Cover::Uncovered => return Ok(()),
        // Closed, minimized, hidden or on another Space.
        Cover::TargetMissing => windows::gone(id),
        Cover::PointOutsideTarget => px_frame::outside(id, local, bounds),
        Cover::Covered(by) => {
            let whole = |(x, y): (f64, f64)| (x.round() as i32, y.round() as i32);
            let app = app_of(by).filter(|name| !name.is_empty() && by.pid != pid as u32);
            let owner = app.unwrap_or_else(|| "the same app".into());
            let detail = format!("window {} of {owner} lies over the point", by.id);
            Refusal::new(RefusalCode::TargetOccluded, detail).at(PixelPoint {
                window: whole(local),
                screen: Some(whole(screen)),
            })
        }
    };
    Err(refusal.target(pid as u32, u64::from(id)))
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

    #[test]
    fn the_real_pointer_moves_only_to_a_point_the_window_shows() {
        let bounds = windows::WindowBounds {
            x: 100.0,
            y: 200.0,
            width: 300.0,
            height: 200.0,
        };
        let check = |cover, app: Option<&str>| {
            let target = (42, 7, &bounds);
            uncovered(target, (120.0, 240.0), (20.0, 40.0), cover, |_| {
                app.map(str::to_owned)
            })
        };
        assert!(check(Cover::Uncovered, None).is_ok());
        let over = |pid, id| Cover::Covered(Window { pid, id });
        for (cover, app, code, said) in [
            (Cover::TargetMissing, None, "window_not_found", "closed"),
            (
                Cover::PointOutsideTarget,
                None,
                "invalid_arguments",
                "outside window 7",
            ),
            (over(99, 55), Some("Finder"), "target_occluded", "Finder"),
            (over(99, 55), Some("Finder"), "target_occluded", "window 55"),
            (over(42, 9), Some(""), "target_occluded", "the same app"),
        ] {
            let refusal = check(cover, app).expect_err("the point does not show the window");
            assert_eq!(refusal.code(), code, "{cover:?}");
            assert!(refusal.to_string().contains(said), "{refusal}");
        }
    }

    #[test]
    fn a_window_still_covered_after_its_raise_is_not_pressed() {
        use std::cell::Cell;
        let (raised, reads) = (Cell::new(0), Cell::new(0));
        let raise = || raised.set(raised.get() + 1);
        let on_third_read = || {
            reads.set(reads.get() + 1);
            raised.get() == 1 && reads.get() == 3
        };
        assert!(raised_within(Duration::from_secs(5), on_third_read, raise));
        assert_eq!((raised.get(), reads.get()), (1, 3));
        assert!(!raised_within(Duration::ZERO, || false, raise));
        assert_eq!(raised.get(), 2);
    }
}

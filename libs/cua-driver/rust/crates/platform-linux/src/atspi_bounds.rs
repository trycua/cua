// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure AT-SPI screen-bounds recovery and center projection for Linux.
//!
//! Kept free of X11/D-Bus types so its unit tests run on every host.

use crate::snapshot_queries::plausible_raw_extents;

/// Context for reconstructing screen bounds from `CoordType::Window` extents on
/// X11 when an application has no `_GTK_FRAME_EXTENTS` property and its
/// `CoordType::Screen` extents collapsed onto `(0, 0, w, h)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct X11WindowFallback {
    /// Root-relative origin of the X11 client window.
    pub(crate) client_origin: (i32, i32),
    /// Root-relative origin of the reparenting window-manager frame, if known.
    pub(crate) top_level_origin: Option<(i32, i32)>,
    /// Accessible top-level frame's own `CoordType::Window` origin, if known.
    pub(crate) window_frame_origin: Option<(i32, i32)>,
    /// Whether the accessible top-level frame itself reported plausible
    /// `Screen` extents at `(0, 0)` with the exact size of the client window.
    pub(crate) frame_screen_collapsed: bool,
}

/// Shift `offset` when a renderer bridge reports a negative `CoordType::Window`
/// frame origin (for example Chromium's internal title-bar offset). Positive
/// insets are kept as-is because descendants are already relative to the
/// content origin.
pub(crate) fn rebase_renderer_window_offset(
    mut offset: (i32, i32),
    frame_origin: Option<(i32, i32)>,
) -> (i32, i32) {
    if let Some((frame_x, frame_y)) = frame_origin {
        if frame_x < 0 {
            offset.0 = offset.0.saturating_sub(frame_x);
        }
        if frame_y < 0 {
            offset.1 = offset.1.saturating_sub(frame_y);
        }
    }
    offset
}

/// Whether raw `CoordType::Screen` extents collapsed onto `(0, 0)` while still
/// carrying a real width and height (the GTK4 AT-SPI behavior, where
/// `GetExtents(Screen)` returns `(0, 0, w, h)` for every widget).
pub(crate) fn is_collapsed_screen_origin(raw: (i32, i32, i32, i32)) -> bool {
    plausible_raw_extents(raw) && raw.0 == 0 && raw.1 == 0
}

/// Return `(client_origin, frame_screen_collapsed)` when an X11 window without
/// `_GTK_FRAME_EXTENTS` may recover collapsed `(0, 0, w, h)` `Screen` extents
/// from `CoordType::Window` extents.
///
/// Returns `None` when the top-level accessible frame reports a non-zero
/// `Screen` origin (live screen coordinates) or a plausible size that differs
/// from the X11 client window (another window's frame, DIP scaling, or a
/// WM-framed GTK3/VCL window).
pub(crate) fn collapsed_x11_window_origin(
    x11_window: (i32, i32, i32, i32),
    accessible_frame: Option<(i32, i32, i32, i32)>,
) -> Option<((i32, i32), bool)> {
    let mut frame_screen_collapsed = false;
    if let Some(frame) = accessible_frame {
        if plausible_raw_extents(frame) {
            if frame.0 != 0 || frame.1 != 0 {
                return None;
            }
            if (frame.2, frame.3) != (x11_window.2, x11_window.3) {
                return None;
            }
            frame_screen_collapsed = true;
        }
    }
    Some(((x11_window.0, x11_window.1), frame_screen_collapsed))
}

/// Reconstruct screen bounds from `CoordType::Window` extents when
/// `raw_screen` collapsed onto `(0, 0, w, h)`.
///
/// Returns `None` when `raw_screen` is not collapsed, `raw_window` is unusable
/// or still anchored at `(0, 0)` (leaving the caller's existing rebase or raw
/// screen projection intact), or an unconfirmed frame's WM origin explains a
/// genuine `(0, 0)` screen hit on a window dragged past the top-left edge.
pub(crate) fn resolve_collapsed_x11_screen_extents(
    raw_screen: (i32, i32, i32, i32),
    raw_window: (i32, i32, i32, i32),
    fallback: X11WindowFallback,
) -> Option<(i32, i32, u32, u32)> {
    if !is_collapsed_screen_origin(raw_screen) || !plausible_raw_extents(raw_window) {
        return None;
    }
    let (wx, wy, ww, wh) = raw_window;
    if wx == 0 && wy == 0 {
        return None;
    }
    if !fallback.frame_screen_collapsed {
        if let Some((tlx, tly)) = fallback.top_level_origin {
            if tlx.checked_add(wx) == Some(0) && tly.checked_add(wy) == Some(0) {
                return None;
            }
        }
    }
    let (origin_x, origin_y) =
        rebase_renderer_window_offset(fallback.client_origin, fallback.window_frame_origin);
    let projected_x = wx.checked_add(origin_x)?;
    let projected_y = wy.checked_add(origin_y)?;
    Some((projected_x, projected_y, ww as u32, wh as u32))
}

/// Screen center `(cx, cy)` and `[x, y, width, height]` rectangle for
/// non-empty bounds. Returns `None` when width or height is zero so callers
/// skip cursor motion gracefully instead of pointing at a degenerate corner.
pub(crate) fn bounds_center_and_rect(
    bounds: (i32, i32, u32, u32),
) -> Option<((f64, f64), [f64; 4])> {
    let (x, y, w, h) = bounds;
    if w == 0 || h == 0 {
        return None;
    }
    let rect = [f64::from(x), f64::from(y), f64::from(w), f64::from(h)];
    Some(((rect[0] + rect[2] / 2.0, rect[1] + rect[3] / 2.0), rect))
}

#[cfg(test)]
mod tests {
    use super::{
        bounds_center_and_rect, collapsed_x11_window_origin, is_collapsed_screen_origin,
        rebase_renderer_window_offset, resolve_collapsed_x11_screen_extents, X11WindowFallback,
    };

    #[test]
    fn gtk4_collapsed_screen_extents_without_frame_extents_recover_from_window_coords() {
        // Reproduces #9658: GTK4 gnome-calculator at (1300, 160), 560x760 under
        // Openbox (no _GTK_FRAME_EXTENTS), where every widget's Screen extents
        // collapse to (0, 0, w, h) while Window extents remain distinct.
        let x11_window = (1300, 160, 560, 760);
        let (client_origin, frame_screen_collapsed) =
            collapsed_x11_window_origin(x11_window, Some((0, 0, 560, 760)))
                .expect("matching collapsed frame enables fallback");
        assert_eq!(client_origin, (1300, 160));
        assert!(frame_screen_collapsed);

        let fallback = X11WindowFallback {
            client_origin,
            top_level_origin: Some((1299, 138)),
            window_frame_origin: Some((0, 0)),
            frame_screen_collapsed,
        };

        let nine_bounds =
            resolve_collapsed_x11_screen_extents((0, 0, 102, 44), (228, 554, 102, 44), fallback)
                .expect("button 9 recovers from Window coords");
        assert_eq!(nine_bounds, (1528, 714, 102, 44));
        assert_eq!(
            bounds_center_and_rect(nine_bounds),
            Some(((1579.0, 736.0), [1528.0, 714.0, 102.0, 44.0]))
        );

        // An equal-sized sibling button must not collapse onto the same point.
        let seven_bounds =
            resolve_collapsed_x11_screen_extents((0, 0, 102, 44), (12, 554, 102, 44), fallback)
                .expect("button 7 recovers from Window coords");
        assert_eq!(
            bounds_center_and_rect(seven_bounds).map(|(center, _)| center),
            Some((1363.0, 736.0))
        );
    }

    #[test]
    fn collapsed_origin_handles_zero_origin_windows_and_missing_or_sentinel_frames() {
        assert_eq!(
            collapsed_x11_window_origin((0, 0, 560, 760), Some((0, 0, 560, 760))),
            Some(((0, 0), true))
        );
        for frame in [None, Some((0, 0, 0, 0)), Some((-1, -1, -1, -1))] {
            assert_eq!(
                collapsed_x11_window_origin((1300, 160, 560, 760), frame),
                Some(((1300, 160), false)),
                "{frame:?}"
            );
        }
    }

    #[test]
    fn non_collapsed_mismatched_and_dip_frames_opt_out() {
        // Live screen coordinates (including near-origin windows).
        assert_eq!(
            collapsed_x11_window_origin((100, 200, 800, 600), Some((100, 200, 800, 600))),
            None
        );
        assert_eq!(
            collapsed_x11_window_origin((1, 1, 800, 600), Some((1, 1, 800, 600))),
            None
        );
        // Chromium DIP frame at device scale 2.
        assert_eq!(
            collapsed_x11_window_origin((604, 80, 1584, 1132), Some((0, 0, 792, 566))),
            None
        );
        // Another window's top bar while targeting a popup.
        assert_eq!(
            collapsed_x11_window_origin((171, 205, 155, 33), Some((0, 0, 1280, 27))),
            None
        );
        // GTK3 WM-framed window placed at the screen corner.
        assert_eq!(
            collapsed_x11_window_origin((5, 29, 640, 480), Some((0, 0, 650, 514))),
            None
        );
    }

    #[test]
    fn resolve_collapsed_handles_edge_cases_and_preserves_other_toolkits() {
        let fallback = X11WindowFallback {
            client_origin: (1300, 160),
            top_level_origin: Some((1299, 138)),
            window_frame_origin: None,
            frame_screen_collapsed: false,
        };
        assert!(!is_collapsed_screen_origin((200, 100, 80, 30)));
        assert!(!is_collapsed_screen_origin((0, 0, 0, 0)));
        assert!(is_collapsed_screen_origin((0, 0, 102, 44)));

        // Non-collapsed Screen extents stay on the caller's normal path.
        assert_eq!(
            resolve_collapsed_x11_screen_extents((200, 100, 80, 30), (200, 100, 80, 30), fallback),
            None
        );
        // Window (0, 0) defers to the caller's screen rebase or raw projection.
        assert_eq!(
            resolve_collapsed_x11_screen_extents((0, 0, 102, 44), (0, 0, 102, 44), fallback),
            None
        );
        // Sentinel or empty Window extents are ignored.
        for bad_window in [(0, 0, 0, 0), (10, 10, 1, 10), (i32::MIN, 0, 10, 10)] {
            assert_eq!(
                resolve_collapsed_x11_screen_extents((0, 0, 102, 44), bad_window, fallback),
                None,
                "{bad_window:?}"
            );
        }
        // Unconfirmed frame dragged past top-left: preserve genuine Screen (0, 0).
        let offscreen_real = X11WindowFallback {
            client_origin: (-226, -530),
            top_level_origin: Some((-228, -554)),
            window_frame_origin: None,
            frame_screen_collapsed: false,
        };
        assert_eq!(
            resolve_collapsed_x11_screen_extents(
                (0, 0, 102, 44),
                (228, 554, 102, 44),
                offscreen_real
            ),
            None
        );
        // Confirmed collapsed frame dragged past top-left still uses client origin.
        let offscreen_collapsed = X11WindowFallback {
            frame_screen_collapsed: true,
            ..offscreen_real
        };
        assert_eq!(
            resolve_collapsed_x11_screen_extents(
                (0, 0, 102, 44),
                (228, 554, 102, 44),
                offscreen_collapsed
            ),
            Some((2, 24, 102, 44))
        );
        // Negative renderer window frame origin is rebased before adding Window coords.
        let renderer = X11WindowFallback {
            client_origin: (604, 80),
            top_level_origin: Some((600, 50)),
            window_frame_origin: Some((-8, -29)),
            frame_screen_collapsed: true,
        };
        assert_eq!(
            resolve_collapsed_x11_screen_extents((0, 0, 100, 30), (-8, -29, 100, 30), renderer),
            Some((604, 80, 100, 30))
        );
        assert_eq!(
            rebase_renderer_window_offset((100, 50), Some((-8, 29))),
            (108, 50)
        );
        // Secondary monitor origin and integer overflow safety.
        let secondary = X11WindowFallback {
            client_origin: (1920, 0),
            top_level_origin: None,
            window_frame_origin: None,
            frame_screen_collapsed: false,
        };
        assert_eq!(
            resolve_collapsed_x11_screen_extents((0, 0, 102, 44), (228, 554, 102, 44), secondary),
            Some((2148, 554, 102, 44))
        );
        let overflow = X11WindowFallback {
            client_origin: (i32::MAX, 0),
            top_level_origin: None,
            window_frame_origin: None,
            frame_screen_collapsed: false,
        };
        assert_eq!(
            resolve_collapsed_x11_screen_extents((0, 0, 102, 44), (1, 0, 102, 44), overflow),
            None
        );
    }

    #[test]
    fn bounds_center_and_rect_rejects_zero_dimensions() {
        for empty in [(0, 0, 0, 0), (1300, 160, 0, 44), (1300, 160, 102, 0)] {
            assert_eq!(bounds_center_and_rect(empty), None, "{empty:?}");
        }
        assert_eq!(
            bounds_center_and_rect((1528, 714, 102, 44)),
            Some(((1579.0, 736.0), [1528.0, 714.0, 102.0, 44.0]))
        );
    }
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure AT-SPI screen-bounds recovery and center projection for Linux.
//!
//! Kept free of X11/D-Bus types so its unit tests run on every host.

use crate::snapshot_queries::plausible_raw_extents;

/// Parsed `_GTK_FRAME_EXTENTS` property (`CARDINAL[4]` = `[left, right, top, bottom]`).
///
/// Represents the invisible client-side-decoration shadow margins inside an
/// outer X11 client window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct GtkFrameExtents {
    pub(crate) left: i32,
    pub(crate) right: i32,
    pub(crate) top: i32,
    pub(crate) bottom: i32,
}

impl GtkFrameExtents {
    /// Parse a raw X11 `_GTK_FRAME_EXTENTS` `CARDINAL[4]` slice
    /// (`[left, right, top, bottom]`). Returns `None` when fewer than 4 values
    /// are present or any value exceeds `i32::MAX`.
    pub(crate) fn from_cardinals(vals: &[u32]) -> Option<Self> {
        if vals.len() < 4 {
            return None;
        }
        Some(Self {
            left: i32::try_from(vals[0]).ok()?,
            right: i32::try_from(vals[1]).ok()?,
            top: i32::try_from(vals[2]).ok()?,
            bottom: i32::try_from(vals[3]).ok()?,
        })
    }

    /// True when all four shadow margins are non-positive (for example a
    /// maximized or tiled window that still advertises the property).
    pub(crate) fn is_empty(self) -> bool {
        self.left <= 0 && self.right <= 0 && self.top <= 0 && self.bottom <= 0
    }

    /// Clamped `(left, top)` inset that fits strictly inside
    /// `(window_width, window_height)`.
    ///
    /// Negative values are clamped to `0`. On any axis where opposing margins
    /// consume the entire window (`left + right >= width` or
    /// `top + bottom >= height`), the inset is clamped to `0` so malformed or
    /// stale extents cannot push coordinates outside the window.
    pub(crate) fn clamped_inset(self, window_width: i32, window_height: i32) -> (i32, i32) {
        let left = self.left.max(0);
        let right = self.right.max(0);
        let top = self.top.max(0);
        let bottom = self.bottom.max(0);
        let x = if window_width > 0 && i64::from(left) + i64::from(right) < i64::from(window_width)
        {
            left
        } else {
            0
        };
        let y =
            if window_height > 0 && i64::from(top) + i64::from(bottom) < i64::from(window_height) {
                top
            } else {
                0
            };
        (x, y)
    }

    /// Screen origin of the visible content area inside `x11_window`
    /// (`(ox + left, oy + top)` using [`Self::clamped_inset`]), or `None` on
    /// `i32` overflow.
    pub(crate) fn content_origin(self, x11_window: (i32, i32, i32, i32)) -> Option<(i32, i32)> {
        let (left, top) = self.clamped_inset(x11_window.2, x11_window.3);
        Some((
            x11_window.0.checked_add(left)?,
            x11_window.1.checked_add(top)?,
        ))
    }
}

/// Whether a `CoordType::Screen` answer can be used as is. GTK 4.6 (Ubuntu
/// 22.04) reports correct Screen extents while its `CoordType::Window`
/// extents are relative to the *outer* X11 window (shadow included), so the
/// `_GTK_FRAME_EXTENTS` reconstruction lands `(left, top)` px too far; newer
/// GTK4 instead collapses Screen extents to `(0, 0)`. Trust a Screen answer
/// when it is neither that sentinel nor completely off the display.
pub(crate) fn screen_extents_trusted(
    raw: (i32, i32, i32, i32),
    display: Option<(u32, u32)>,
) -> bool {
    let (x, y, w, h) = raw;
    if !plausible_raw_extents(raw) || (x == 0 && y == 0) {
        return false;
    }
    match display {
        Some((dw, dh)) => {
            i64::from(x) < i64::from(dw)
                && i64::from(y) < i64::from(dh)
                && i64::from(x) + i64::from(w) > 0
                && i64::from(y) + i64::from(h) > 0
        }
        None => true,
    }
}

/// How [`resolve_x11_gtk_window_offset`] determined the `CoordType::Window`
/// origin on screen for an X11 window advertising `_GTK_FRAME_EXTENTS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum X11WindowOffsetSource {
    /// Measured directly from the top-level accessible frame's trusted
    /// `CoordType::Screen` origin minus its same-sized `CoordType::Window`
    /// origin. Already incorporates any frame-origin shift (such as Firefox's
    /// positive title-bar offset or Chromium's negative renderer offset).
    MeasuredFrame,
    /// `Screen` extents were collapsed or unavailable, and the top-level
    /// accessible frame's `CoordType::Window` size matches the outer X11
    /// client window (shadow included), so `Window` coordinates start at the
    /// outer X11 origin rather than inside `_GTK_FRAME_EXTENTS`.
    OuterWindow,
    /// Fallback when `Screen` extents are collapsed and the frame does not
    /// cover the outer X11 window (for example modern GTK4): outer X11 origin
    /// plus clamped `_GTK_FRAME_EXTENTS.(left, top)`.
    ContentInset,
}

/// Resolved additive offset turning an element's `CoordType::Window` extents
/// into X11 screen coordinates, together with how it was established.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct X11WindowOffset {
    pub(crate) origin: (i32, i32),
    pub(crate) source: X11WindowOffsetSource,
}

/// Measure `CoordType::Window -> CoordType::Screen` translation from a
/// top-level accessible frame's own `Screen` and `Window` extents.
///
/// Returns `None` when `frame_screen` is untrusted (including GTK4's `(0, 0)`
/// collapse), `frame_window` is implausible, their sizes differ (e.g. mixed
/// logical/physical DPI units), subtraction overflows, or `frame_screen` is a
/// broken near-origin renderer-local coordinate for an outer-sized X11 window
/// placed elsewhere.
pub(crate) fn measured_x11_frame_offset(
    x11_window: (i32, i32, i32, i32),
    frame_screen: (i32, i32, i32, i32),
    frame_window: (i32, i32, i32, i32),
    display: Option<(u32, u32)>,
) -> Option<(i32, i32)> {
    if !screen_extents_trusted(frame_screen, display)
        || !plausible_raw_extents(frame_window)
        || (frame_screen.2, frame_screen.3) != (frame_window.2, frame_window.3)
    {
        return None;
    }
    let (ox, oy, ow, oh) = x11_window;
    // Reject broken renderer-local "Screen" extents clustered near (0, 0) when
    // the X11 window of the same outer size sits elsewhere (matches
    // `screen_extent_rebase`).
    let near_origin = frame_screen.0.abs() <= 2 && frame_screen.1.abs() <= 2;
    let same_outer_size = (frame_screen.2, frame_screen.3) == (ow, oh);
    let far_from_x11 = (i64::from(ox) - i64::from(frame_screen.0)).abs() > 2
        || (i64::from(oy) - i64::from(frame_screen.1)).abs() > 2;
    if near_origin && same_outer_size && far_from_x11 {
        return None;
    }
    Some((
        frame_screen.0.checked_sub(frame_window.0)?,
        frame_screen.1.checked_sub(frame_window.1)?,
    ))
}

/// Resolve the additive offset that converts AT-SPI `CoordType::Window`
/// extents into X11 screen coordinates for a window advertising
/// `_GTK_FRAME_EXTENTS`.
///
/// Chromium, Electron, Firefox, GTK3, and GTK 4.6 all set `_GTK_FRAME_EXTENTS`
/// when drawing client-side shadows, yet their `CoordType::Window` coordinates
/// do not start inside the shadow inset (unlike modern GTK4, whose `Screen`
/// extents collapse to `(0, 0)` while `Window` starts at the content origin).
///
/// Resolution order:
/// 1. Trusted `frame_screen` and same-sized `frame_window`: use
///    `frame_screen - frame_window` directly (without running
///    [`rebase_renderer_window_offset`] a second time).
/// 2. Collapsed or missing `frame_screen` with non-empty `extents` and
///    `frame_window` matching the outer X11 window size: use `(ox, oy)`
///    rebased for any negative renderer `frame_window` origin (e.g. a shadowed
///    Chromium window whose outer top-left sits at `(0, 0)`).
/// 3. Otherwise use `extents.content_origin(x11_window)` rebased for any
///    negative renderer `frame_window` origin (modern GTK4).
pub(crate) fn resolve_x11_gtk_window_offset(
    x11_window: (i32, i32, i32, i32),
    extents: GtkFrameExtents,
    frame_screen: Option<(i32, i32, i32, i32)>,
    frame_window: Option<(i32, i32, i32, i32)>,
    display: Option<(u32, u32)>,
) -> Option<X11WindowOffset> {
    if let (Some(screen), Some(window)) = (frame_screen, frame_window) {
        if let Some(origin) = measured_x11_frame_offset(x11_window, screen, window, display) {
            return Some(X11WindowOffset {
                origin,
                source: X11WindowOffsetSource::MeasuredFrame,
            });
        }
    }
    let plausible_window = frame_window.filter(|&w| plausible_raw_extents(w));
    let frame_window_origin = plausible_window.map(|(x, y, _, _)| (x, y));
    if !extents.is_empty() {
        if let Some((_, _, fw, fh)) = plausible_window {
            let (ox, oy, ow, oh) = x11_window;
            if ow > 0 && oh > 0 && (fw, fh) == (ow, oh) {
                return Some(X11WindowOffset {
                    origin: rebase_renderer_window_offset((ox, oy), frame_window_origin),
                    source: X11WindowOffsetSource::OuterWindow,
                });
            }
        }
    }
    let content = extents.content_origin(x11_window)?;
    Some(X11WindowOffset {
        origin: rebase_renderer_window_offset(content, frame_window_origin),
        source: X11WindowOffsetSource::ContentInset,
    })
}

/// Convert a screen point into toolkit `CoordType::Window` coordinates for an
/// X11 `GetAccessibleAtPoint` query.
///
/// Confirmed frame offsets (`MeasuredFrame` or `OuterWindow`) are subtracted
/// directly so Chromium, Firefox, GTK3, and GTK 4.6 never have an unapplied
/// `_GTK_FRAME_EXTENTS` shadow removed (even when a widget sits at `(0, 0)`).
/// Unconfirmed `ContentInset` fallbacks only subtract the inset when the
/// target element's `Screen` extents actually collapsed (modern GTK4).
pub(crate) fn resolve_x11_hit_window_coords(
    screen: (i32, i32),
    client_origin: (i32, i32),
    gtk_inset: Option<(i32, i32)>,
    screen_extents_collapsed: bool,
    resolved: Option<X11WindowOffset>,
) -> (i32, i32) {
    let origin = match resolved {
        Some(X11WindowOffset {
            origin,
            source: X11WindowOffsetSource::MeasuredFrame | X11WindowOffsetSource::OuterWindow,
        }) => origin,
        Some(X11WindowOffset {
            origin,
            source: X11WindowOffsetSource::ContentInset,
        }) if screen_extents_collapsed => origin,
        _ if screen_extents_collapsed => match gtk_inset {
            Some((left, top)) => (
                client_origin.0.saturating_add(left),
                client_origin.1.saturating_add(top),
            ),
            None => client_origin,
        },
        _ => client_origin,
    };
    (
        screen.0.saturating_sub(origin.0),
        screen.1.saturating_sub(origin.1),
    )
}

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
        measured_x11_frame_offset, rebase_renderer_window_offset,
        resolve_collapsed_x11_screen_extents, resolve_x11_gtk_window_offset,
        resolve_x11_hit_window_coords, screen_extents_trusted, GtkFrameExtents, X11WindowFallback,
        X11WindowOffset, X11WindowOffsetSource,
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

    #[test]
    fn gtk_frame_extents_parses_symmetric_asymmetric_zero_and_rejects_invalid() {
        // Symmetric sides (Chromium / GTK4 typical CSD shadow).
        assert_eq!(
            GtkFrameExtents::from_cardinals(&[22, 22, 19, 25]),
            Some(GtkFrameExtents {
                left: 22,
                right: 22,
                top: 19,
                bottom: 25,
            })
        );
        // Fully asymmetric [left, right, top, bottom].
        assert_eq!(
            GtkFrameExtents::from_cardinals(&[10, 20, 30, 40]),
            Some(GtkFrameExtents {
                left: 10,
                right: 20,
                top: 30,
                bottom: 40,
            })
        );
        // Zero extents (maximized or tiled window).
        let zero = GtkFrameExtents::from_cardinals(&[0, 0, 0, 0]).unwrap();
        assert!(zero.is_empty());
        assert_eq!(zero.clamped_inset(1280, 773), (0, 0));
        // Trailing cardinals ignored; short slices and values > i32::MAX rejected.
        assert!(GtkFrameExtents::from_cardinals(&[1, 2, 3, 4, 5]).is_some());
        assert_eq!(GtkFrameExtents::from_cardinals(&[]), None);
        assert_eq!(GtkFrameExtents::from_cardinals(&[22, 22, 19]), None);
        assert_eq!(GtkFrameExtents::from_cardinals(&[u32::MAX, 0, 0, 0]), None);
        assert_eq!(
            GtkFrameExtents::from_cardinals(&[0, (i32::MAX as u32) + 1, 0, 0]),
            None
        );
    }

    #[test]
    fn gtk_frame_extents_clamps_negative_oversized_and_overflowing_values() {
        // Negative margins clamp to zero.
        let neg = GtkFrameExtents {
            left: -10,
            right: -5,
            top: -8,
            bottom: -2,
        };
        assert!(neg.is_empty());
        assert_eq!(neg.clamped_inset(800, 600), (0, 0));

        // Mixed negative and valid margins.
        let mixed = GtkFrameExtents {
            left: -4,
            right: 20,
            top: 15,
            bottom: -3,
        };
        assert!(!mixed.is_empty());
        assert_eq!(mixed.clamped_inset(800, 600), (0, 15));

        // Oversized extents on one axis collapse that axis to 0 while keeping
        // the valid axis intact.
        let wide = GtkFrameExtents {
            left: 500,
            right: 500,
            top: 19,
            bottom: 25,
        };
        assert_eq!(wide.clamped_inset(800, 600), (0, 19));
        // Exact full-width consumption (no positive content width) collapses.
        let exact_full = GtkFrameExtents {
            left: 60,
            right: 40,
            top: 59,
            bottom: 40,
        };
        assert_eq!(exact_full.clamped_inset(100, 100), (0, 59));
        // Non-positive window dimensions yield (0, 0).
        assert_eq!(exact_full.clamped_inset(0, -10), (0, 0));

        // Content origin overflow returns None instead of wrapping/panicking.
        let normal = GtkFrameExtents {
            left: 22,
            right: 22,
            top: 19,
            bottom: 25,
        };
        assert_eq!(normal.content_origin((i32::MAX - 5, 10, 1000, 800)), None);
        assert_eq!(normal.content_origin((10, i32::MAX - 5, 1000, 800)), None);
        // Negative window origin (shadow off-screen left/top) adds cleanly.
        assert_eq!(normal.content_origin((-22, -19, 1050, 748)), Some((0, 0)));
        assert_eq!(
            normal.content_origin((-100, -80, 1050, 748)),
            Some((-78, -61))
        );
    }

    #[test]
    fn screen_extents_trusted_handles_overflow_and_edges() {
        let display = Some((1920, 1080));
        assert!(screen_extents_trusted((76, 42, 1050, 748), display));
        assert!(screen_extents_trusted((-22, -19, 1050, 748), display));
        assert!(screen_extents_trusted((-99, 0, 100, 100), display));
        assert!(!screen_extents_trusted((0, 0, 1050, 748), display));
        assert!(!screen_extents_trusted((-100, 0, 100, 100), display));
        assert!(!screen_extents_trusted((1920, 0, 100, 100), display));
        assert!(screen_extents_trusted(
            (i32::MAX, 0, 100, 100),
            Some((u32::MAX, u32::MAX))
        ));
        assert!(!screen_extents_trusted((i32::MAX, 0, 100, 100), display));
    }

    #[test]
    fn chrome_and_firefox_normal_windows_do_not_double_count_gtk_frame_extents() {
        let display = Some((1280, 800));
        // Reproduces #10679: Chrome on GNOME/X11 with _GTK_FRAME_EXTENTS = [22, 22, 19, 25].
        let chrome_window = (76, 42, 1050, 748);
        let chrome_extents = GtkFrameExtents {
            left: 22,
            right: 22,
            top: 19,
            bottom: 25,
        };
        assert_eq!(
            resolve_x11_gtk_window_offset(
                chrome_window,
                chrome_extents,
                Some((76, 42, 1050, 748)),
                Some((0, 0, 1050, 748)),
                display,
            ),
            Some(X11WindowOffset {
                origin: (76, 42),
                source: X11WindowOffsetSource::MeasuredFrame,
            })
        );

        // Asymmetric shadow on Chrome still yields the exact outer origin.
        let asym = GtkFrameExtents {
            left: 12,
            right: 34,
            top: 9,
            bottom: 41,
        };
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (120, 60, 1046, 750),
                asym,
                Some((120, 60, 1046, 750)),
                Some((0, 0, 1046, 750)),
                display,
            ),
            Some(X11WindowOffset {
                origin: (120, 60),
                source: X11WindowOffsetSource::MeasuredFrame,
            })
        );

        // Firefox on GNOME/X11: accessible frame starts below the title bar (0, 37).
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (66, 32, 1085, 723),
                GtkFrameExtents {
                    left: 26,
                    right: 26,
                    top: 23,
                    bottom: 29,
                },
                Some((66, 69, 1085, 686)),
                Some((0, 37, 1085, 686)),
                display,
            ),
            Some(X11WindowOffset {
                origin: (66, 32),
                source: X11WindowOffsetSource::MeasuredFrame,
            })
        );

        // Firefox when X11 outer window includes the shadow around (66, 32).
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (40, 9, 1137, 775),
                GtkFrameExtents {
                    left: 26,
                    right: 26,
                    top: 23,
                    bottom: 29,
                },
                Some((66, 69, 1085, 686)),
                Some((0, 37, 1085, 686)),
                display,
            ),
            Some(X11WindowOffset {
                origin: (66, 32),
                source: X11WindowOffsetSource::MeasuredFrame,
            })
        );
    }

    #[test]
    fn chrome_at_origin_or_with_collapsed_screen_uses_outer_window_not_shadow_inset() {
        let display = Some((1280, 800));
        let chrome_extents = GtkFrameExtents {
            left: 22,
            right: 22,
            top: 19,
            bottom: 25,
        };
        // Outer X11 window at (0, 0): Screen (0, 0) fails screen_extents_trusted,
        // yet Window size matches the outer X11 window (shadow included).
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (0, 0, 1050, 748),
                chrome_extents,
                Some((0, 0, 1050, 748)),
                Some((0, 0, 1050, 748)),
                display,
            ),
            Some(X11WindowOffset {
                origin: (0, 0),
                source: X11WindowOffsetSource::OuterWindow,
            })
        );

        // Broken renderer-local Screen extents (1, 0) for a window at (155, 149)
        // must not hijack the offset to (1, 0).
        assert_eq!(
            measured_x11_frame_offset(
                (155, 149, 1050, 748),
                (1, 0, 1050, 748),
                (0, 0, 1050, 748),
                display,
            ),
            None
        );
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (155, 149, 1050, 748),
                chrome_extents,
                Some((1, 0, 1050, 748)),
                Some((0, 0, 1050, 748)),
                display,
            ),
            Some(X11WindowOffset {
                origin: (155, 149),
                source: X11WindowOffsetSource::OuterWindow,
            })
        );

        // Window genuinely placed at (1, 0) keeps (1, 0).
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (1, 0, 1050, 748),
                chrome_extents,
                Some((1, 0, 1050, 748)),
                Some((0, 0, 1050, 748)),
                display,
            ),
            Some(X11WindowOffset {
                origin: (1, 0),
                source: X11WindowOffsetSource::MeasuredFrame,
            })
        );

        // Missing Screen query still falls back to OuterWindow when Window matches.
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (76, 42, 1050, 748),
                chrome_extents,
                None,
                Some((0, 0, 1050, 748)),
                display,
            ),
            Some(X11WindowOffset {
                origin: (76, 42),
                source: X11WindowOffsetSource::OuterWindow,
            })
        );

        // Negative window origin (shadow hanging off screen top-left).
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (-22, -19, 1050, 748),
                chrome_extents,
                Some((-22, -19, 1050, 748)),
                Some((0, 0, 1050, 748)),
                display,
            ),
            Some(X11WindowOffset {
                origin: (-22, -19),
                source: X11WindowOffsetSource::MeasuredFrame,
            })
        );
    }

    #[test]
    fn negative_renderer_window_origin_is_rebased_once_never_twice() {
        let display = Some((1920, 1080));
        let extents = GtkFrameExtents {
            left: 22,
            right: 22,
            top: 19,
            bottom: 25,
        };
        // Measured path: Screen - Window already subtracts (-8, -29).
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (100, 50, 800, 600),
                extents,
                Some((100, 50, 800, 600)),
                Some((-8, -29, 800, 600)),
                display,
            ),
            Some(X11WindowOffset {
                origin: (108, 79),
                source: X11WindowOffsetSource::MeasuredFrame,
            })
        );
        // OuterWindow path: collapsed Screen, negative Window origin rebased once.
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (100, 50, 800, 600),
                extents,
                Some((0, 0, 800, 600)),
                Some((-8, -29, 800, 600)),
                display,
            ),
            Some(X11WindowOffset {
                origin: (108, 79),
                source: X11WindowOffsetSource::OuterWindow,
            })
        );
    }

    #[test]
    fn gtk4_collapsed_screen_extents_keep_content_inset_and_gtk3_uses_measured() {
        let display = Some((1920, 1080));
        let gtk4_extents = GtkFrameExtents {
            left: 61,
            right: 61,
            top: 55,
            bottom: 67,
        };
        // Modern GTK4: outer X11 window is 822x642, content frame is 700x520,
        // Screen collapses to (0, 0, 700, 520).
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (400, 40, 822, 642),
                gtk4_extents,
                Some((0, 0, 700, 520)),
                Some((0, 0, 700, 520)),
                display,
            ),
            Some(X11WindowOffset {
                origin: (461, 95),
                source: X11WindowOffsetSource::ContentInset,
            })
        );
        // GTK4 placed with outer X11 window at (0, 0) still needs (61, 55).
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (0, 0, 822, 642),
                gtk4_extents,
                Some((0, 0, 700, 520)),
                Some((0, 0, 700, 520)),
                display,
            ),
            Some(X11WindowOffset {
                origin: (61, 55),
                source: X11WindowOffsetSource::ContentInset,
            })
        );
        // GTK4 snapped flush so shadow sits off-screen at (-61, -55).
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (-61, -55, 822, 642),
                gtk4_extents,
                Some((0, 0, 700, 520)),
                Some((0, 0, 700, 520)),
                display,
            ),
            Some(X11WindowOffset {
                origin: (0, 0),
                source: X11WindowOffsetSource::ContentInset,
            })
        );
        // GTK4 with asymmetric shadow extents and unavailable frame queries.
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (100, 50, 750, 590),
                GtkFrameExtents {
                    left: 10,
                    right: 40,
                    top: 15,
                    bottom: 55,
                },
                None,
                None,
                display,
            ),
            Some(X11WindowOffset {
                origin: (110, 65),
                source: X11WindowOffsetSource::ContentInset,
            })
        );
        // GTK3 / GTK 4.6 reporting real outer-window Screen extents.
        let gtk3_extents = GtkFrameExtents {
            left: 26,
            right: 26,
            top: 23,
            bottom: 29,
        };
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (400, 40, 822, 642),
                gtk3_extents,
                Some((400, 40, 822, 642)),
                Some((0, 0, 822, 642)),
                display,
            ),
            Some(X11WindowOffset {
                origin: (400, 40),
                source: X11WindowOffsetSource::MeasuredFrame,
            })
        );
        // GTK3 reporting content-relative Screen and Window extents.
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (400, 40, 822, 642),
                gtk3_extents,
                Some((426, 63, 770, 590)),
                Some((0, 0, 770, 590)),
                display,
            ),
            Some(X11WindowOffset {
                origin: (426, 63),
                source: X11WindowOffsetSource::MeasuredFrame,
            })
        );
        // GTK3 reporting content Screen with outer-rooted Window offset.
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (400, 40, 822, 642),
                gtk3_extents,
                Some((426, 63, 770, 590)),
                Some((26, 23, 770, 590)),
                display,
            ),
            Some(X11WindowOffset {
                origin: (400, 40),
                source: X11WindowOffsetSource::MeasuredFrame,
            })
        );
    }

    #[test]
    fn maximized_zero_extents_and_scaled_dpi_cases_resolve_accurately() {
        let zero = GtkFrameExtents::default();
        // Maximized Chrome below a 27 px top bar.
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (0, 27, 1280, 773),
                zero,
                Some((0, 27, 1280, 773)),
                Some((0, 0, 1280, 773)),
                Some((1280, 800)),
            ),
            Some(X11WindowOffset {
                origin: (0, 27),
                source: X11WindowOffsetSource::MeasuredFrame,
            })
        );
        // Maximized GTK4 with collapsed Screen extents.
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (0, 27, 1280, 773),
                zero,
                Some((0, 0, 1280, 773)),
                Some((0, 0, 1280, 773)),
                Some((1280, 800)),
            ),
            Some(X11WindowOffset {
                origin: (0, 27),
                source: X11WindowOffsetSource::ContentInset,
            })
        );

        // 2x HiDPI X11 (physical pixels across X11, extents, and AT-SPI).
        let hidpi_display = Some((2560, 1600));
        let hidpi_extents = GtkFrameExtents {
            left: 44,
            right: 44,
            top: 38,
            bottom: 50,
        };
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (152, 84, 2100, 1496),
                hidpi_extents,
                Some((152, 84, 2100, 1496)),
                Some((0, 0, 2100, 1496)),
                hidpi_display,
            ),
            Some(X11WindowOffset {
                origin: (152, 84),
                source: X11WindowOffsetSource::MeasuredFrame,
            })
        );
        // 2x HiDPI Chrome at (0, 0).
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (0, 0, 2100, 1496),
                hidpi_extents,
                Some((0, 0, 2100, 1496)),
                Some((0, 0, 2100, 1496)),
                hidpi_display,
            ),
            Some(X11WindowOffset {
                origin: (0, 0),
                source: X11WindowOffsetSource::OuterWindow,
            })
        );
        // 1.5x fractional DPI physical pixels.
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (114, 63, 1575, 1122),
                GtkFrameExtents {
                    left: 33,
                    right: 33,
                    top: 29,
                    bottom: 38,
                },
                Some((114, 63, 1575, 1122)),
                Some((0, 0, 1575, 1122)),
                hidpi_display,
            ),
            Some(X11WindowOffset {
                origin: (114, 63),
                source: X11WindowOffsetSource::MeasuredFrame,
            })
        );
        // Both Screen and Window reported in matching 2x DIPs.
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (152, 84, 2100, 1496),
                hidpi_extents,
                Some((76, 42, 1050, 748)),
                Some((0, 0, 1050, 748)),
                hidpi_display,
            ),
            Some(X11WindowOffset {
                origin: (76, 42),
                source: X11WindowOffsetSource::MeasuredFrame,
            })
        );
        // Mismatched Screen (physical) vs Window (DIP) refuses Screen - Window.
        assert_eq!(
            measured_x11_frame_offset(
                (152, 84, 2100, 1496),
                (152, 84, 2100, 1496),
                (0, 0, 1050, 748),
                hidpi_display,
            ),
            None
        );
        // 2x HiDPI GTK4 (physical X11 window/extents, logical collapsed frame).
        assert_eq!(
            resolve_x11_gtk_window_offset(
                (800, 80, 1644, 1284),
                GtkFrameExtents {
                    left: 122,
                    right: 122,
                    top: 110,
                    bottom: 134,
                },
                Some((0, 0, 700, 520)),
                Some((0, 0, 700, 520)),
                Some((3840, 2160)),
            ),
            Some(X11WindowOffset {
                origin: (922, 190),
                source: X11WindowOffsetSource::ContentInset,
            })
        );
    }

    #[test]
    fn resolve_x11_hit_window_coords_respects_offset_source_and_collapse() {
        // Confirmed MeasuredFrame (Chrome) never strips the shadow even if collapsed.
        let chrome = Some(X11WindowOffset {
            origin: (76, 42),
            source: X11WindowOffsetSource::MeasuredFrame,
        });
        assert_eq!(
            resolve_x11_hit_window_coords((168, 111), (76, 42), Some((22, 19)), false, chrome),
            (92, 69)
        );
        assert_eq!(
            resolve_x11_hit_window_coords((76, 42), (76, 42), Some((22, 19)), true, chrome),
            (0, 0)
        );
        // Confirmed OuterWindow (Chrome at (0, 0)) does not strip shadow when collapsed.
        let chrome_origin = Some(X11WindowOffset {
            origin: (0, 0),
            source: X11WindowOffsetSource::OuterWindow,
        });
        assert_eq!(
            resolve_x11_hit_window_coords((30, 25), (0, 0), Some((22, 19)), true, chrome_origin),
            (30, 25)
        );
        // Confirmed MeasuredFrame (Firefox) uses the exact measured Window origin.
        let firefox = Some(X11WindowOffset {
            origin: (66, 32),
            source: X11WindowOffsetSource::MeasuredFrame,
        });
        assert_eq!(
            resolve_x11_hit_window_coords((166, 132), (40, 9), Some((26, 23)), false, firefox),
            (100, 100)
        );
        // Modern GTK4 (ContentInset + collapsed): removes shadow inset.
        let gtk4 = Some(X11WindowOffset {
            origin: (461, 95),
            source: X11WindowOffsetSource::ContentInset,
        });
        assert_eq!(
            resolve_x11_hit_window_coords((504, 506), (400, 40), Some((61, 55)), true, gtk4),
            (43, 411)
        );
        // GTK3 with timed-out frame (ContentInset, NOT collapsed): keeps client_origin.
        assert_eq!(
            resolve_x11_hit_window_coords((504, 506), (400, 40), Some((61, 55)), false, gtk4),
            (104, 466)
        );
        // No resolved frame: falls back to collapsed + gtk_inset.
        assert_eq!(
            resolve_x11_hit_window_coords((504, 506), (400, 40), Some((61, 55)), true, None),
            (43, 411)
        );
        assert_eq!(
            resolve_x11_hit_window_coords((504, 506), (400, 40), None, true, None),
            (104, 466)
        );
    }
}

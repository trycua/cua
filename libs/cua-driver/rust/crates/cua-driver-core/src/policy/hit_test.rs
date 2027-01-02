// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Who receives desktop input. A display point or the keyboard focus names no
//! app, so look up the recipient before sending, and refuse when it is an
//! excluded app or nobody can tell.

use super::Exclusions;
use crate::{
    capture_filter::{bounds_of, InputSurface},
    desktop_state::spawn_blocking,
    os::{Os, Refusal, RefusalCode},
    CaptureFilter,
};
use std::sync::Arc;

type Point = (f64, f64);

/// A half-open rectangle by its edges: left, top, right, bottom.
type Edges = [f64; 4];

fn blocked(message: &'static str) -> Refusal {
    Refusal::new(RefusalCode::ExcludedAppBlocked, message).reason("app_excluded")
}

/// No display is this large. Within it a coordinate and its whole-pixel
/// neighbours are exact, fit `i32`, and `DragPath::lerp` stays on the segment.
const DESKTOP_LIMIT: f64 = 16_777_216.0;

/// Whether some of the leg is inside the rectangle. The left and top edges
/// belong to it, the right and bottom ones do not. A single point is a leg of
/// no length. Rounding can only turn a miss into a hit: the extents compare
/// exactly, and a corner is beside the line only beyond the rounding error.
fn crosses((from, to): (Point, Point), [left, top, right, bottom]: Edges) -> bool {
    let (last_x, last_y) = (right.next_down(), bottom.next_down());
    let apart = |a: f64, b: f64, low: f64, last: f64| a.max(b) < low || a.min(b) > last;
    if apart(from.0, to.0, left, last_x) || apart(from.1, to.1, top, last_y) {
        return false;
    }
    let side = |(x, y): Point| {
        let one = (to.0 - from.0) * (y - from.1);
        let two = (to.1 - from.1) * (x - from.0);
        let (turn, error) = (one - two, 4. * f64::EPSILON * (one.abs() + two.abs()));
        i8::from(turn > error) - i8::from(turn < -error)
    };
    let sides = [(left, top), (last_x, top), (left, last_y), (last_x, last_y)].map(side);
    sides != [1; 4] && sides != [-1; 4]
}

/// What of `frame` shows past everything in front of it. It cuts along the
/// windows' own edges, so no rounding along a leg can close a gap.
fn showing(frame: Edges, in_front: &[Edges]) -> Vec<Edges> {
    let mut pieces = vec![frame];
    for &[l, t, r, b] in in_front {
        pieces = pieces
            .into_iter()
            .flat_map(|piece| {
                let [left, top, right, bottom] = piece;
                if l >= right || r <= left || t >= bottom || b <= top {
                    return vec![piece];
                }
                let (high, low) = (top.max(t), bottom.min(b));
                [
                    [left, top, right, high],
                    [left, low, right, bottom],
                    [left, high, l, low],
                    [r, high, right, low],
                ]
                .into_iter()
                .filter(|[left, top, right, bottom]| left < right && top < bottom)
                .collect()
            })
            .collect();
    }
    pieces
}

/// Where a path can land. A backend may send whole pixels, so a fraction
/// stands for both of its neighbours.
fn landings(path: &[Point]) -> Vec<Vec<Point>> {
    let mut found = vec![path.to_vec()];
    for x in [f64::floor, f64::ceil] {
        for y in [f64::floor, f64::ceil] {
            let rounded: Vec<_> = path.iter().map(|p| (x(p.0), y(p.1))).collect();
            if !found.contains(&rounded) {
                found.push(rounded);
            }
        }
    }
    found
}

/// Whether input along `path` can reach a surface that `allows` refuses. The
/// button is down between two points, so the whole way counts. A surface is
/// out of reach only behind others that surely take the input.
fn reaches_refused(
    surfaces: &[InputSurface],
    own: u32,
    path: &[Point],
    allows: impl Fn(&InputSurface) -> bool,
) -> Result<bool, Refusal> {
    // A NaN is not within the limit either.
    let within = |n: f64| n.abs() <= DESKTOP_LIMIT;
    if !path.iter().all(|&(x, y)| within(x) && within(y)) {
        return Err(blocked("This drag cannot be measured. Nothing was sent."));
    }
    let edges = |surface: &InputSurface| {
        bounds_of(surface.window.bounds)
            .map(|[left, top, width, height]| [left, top, left + width, top + height])
            .map_err(|_| unreadable())
    };
    // The driver's own overlay lets everything through.
    let others = || surfaces.iter().filter(|s| s.window.pid != Some(own));
    let paths = landings(path);
    let legs: Vec<_> = paths
        .iter()
        .flat_map(|path| {
            let sole = (path.len() == 1).then(|| (path[0], path[0]));
            sole.into_iter()
                .chain(path.windows(2).map(|ends| (ends[0], ends[1])))
        })
        .collect();
    for surface in others() {
        let frame = edges(surface)?;
        if !legs.iter().any(|leg| crosses(*leg, frame)) || allows(surface) {
            continue;
        }
        let in_front = others()
            .filter(|other| {
                let place = other.depth.zip(surface.depth);
                other.absorbs && place.is_some_and(|(other, this)| other < this)
            })
            .map(edges)
            .collect::<Result<Vec<_>, _>>()?;
        let pieces = showing(frame, &in_front);
        if pieces
            .iter()
            .any(|piece| legs.iter().any(|leg| crosses(*leg, *piece)))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn unreadable() -> Refusal {
    blocked("The windows under this point cannot be read. Nothing was sent.")
}

impl CaptureFilter {
    /// The inventory says whose surface it is. The process may have further
    /// names, and each of them can exclude it.
    fn allows_input<B: Os>(&self, os: &B, surface: &InputSurface) -> bool {
        let window = &surface.window;
        self.allows(window)
            && window.pid.is_some_and(|pid| {
                let names = os.app_identifiers(pid, Some(window.id));
                !names.iter().any(|name| self.excludes_id(name))
            })
    }
}

impl Exclusions {
    /// Check everything a desktop pointer action touches: its point, or every
    /// waypoint of a drag and the way between them. Reads the same strict
    /// inventory as a filtered capture, off the async threads.
    pub(crate) async fn admit_points<B: Os>(
        self: &Arc<Self>,
        os: &B,
        path: Vec<Point>,
    ) -> Result<(), Refusal> {
        if path.is_empty() || path.iter().any(|(x, y)| !x.is_finite() || !y.is_finite()) {
            return Err(blocked(
                "Desktop input needs a point while apps are excluded.",
            ));
        }
        let (rules, os) = (self.clone(), os.clone());
        let reached = spawn_blocking(move || {
            let surfaces = os
                .visible_surfaces(&rules.filter)
                .map_err(|_| unreadable())?;
            reaches_refused(&surfaces, std::process::id(), &path, |surface| {
                rules.filter.allows_input(&os, surface)
            })
        })
        .await;
        match reached {
            Ok(Ok(false)) => Ok(()),
            Ok(Ok(true)) => Err(blocked(
                "An excluded app is under this point. Nothing was sent.",
            )),
            Ok(Err(refusal)) => Err(refusal),
            Err(_) => Err(unreadable()),
        }
    }

    /// Check who has the keyboard.
    pub(crate) async fn admit_focus<B: Os>(self: &Arc<Self>, os: &B) -> Result<(), Refusal> {
        let (rules, os) = (self.clone(), os.clone());
        let front = spawn_blocking(move || crate::active_context::read(&os, Some(&rules)))
            .await
            .map_err(Refusal::task)
            .and_then(|read| read)
            .map_err(|_| blocked("The app with keyboard focus cannot be read."))?;
        if front.excluded || front.frontmost_pid.is_none() {
            return Err(blocked(
                "An excluded or unknown app has keyboard focus. Nothing was sent.",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{accessibility::Frame, capture_filter::CaptureWindow};

    const OWN: u32 = 999;
    const VAULT: u32 = 1;

    fn surface(pid: u32, [x, y, w, h]: [f64; 4], depth: Option<usize>) -> InputSurface {
        InputSurface {
            window: CaptureWindow {
                id: pid.into(),
                pid: Some(pid),
                identifiers: vec![format!("app{pid}")],
                bounds: Frame::Points([x, y, w, h]),
            },
            depth,
            absorbs: true,
        }
    }

    fn reached(surfaces: &[InputSurface], path: &[Point]) -> bool {
        let allows = |s: &InputSurface| s.window.pid != Some(VAULT);
        reaches_refused(surfaces, OWN, path, allows).unwrap()
    }

    #[test]
    fn a_point_is_refused_where_the_excluded_window_shows() {
        // The editor covers the right half of the vault.
        let surfaces = [
            surface(2, [50., 0., 100., 100.], Some(0)),
            surface(VAULT, [0., 0., 100., 100.], Some(1)),
        ];
        for (point, expected) in [
            ((10., 10.), true),
            ((0., 0.), true),
            ((60., 10.), false),
            ((149., 10.), false),
            ((50., 10.), false),
            ((150., 10.), false),
            ((10., 100.), false),
            // Whole-pixel delivery can land on the vault's side.
            ((49.6, 10.), true),
            ((-0.4, 10.), true),
        ] {
            assert_eq!(reached(&surfaces, &[point]), expected, "{point:?}");
        }
    }

    #[test]
    fn an_unknown_order_never_hides_an_excluded_window() {
        let rect = [0., 0., 100., 100.];
        for (front, vault) in [(None, Some(1)), (Some(0), None), (None, None)] {
            let surfaces = [surface(2, rect, front), surface(VAULT, rect, vault)];
            assert!(reached(&surfaces, &[(10., 10.)]), "{front:?} {vault:?}");
        }
    }

    /// A click-through panel over a password manager must not hide it, and a
    /// password manager's own panel counts on whatever layer it is.
    #[test]
    fn what_lets_input_through_hides_nothing() {
        let rect = [0., 0., 100., 100.];
        let mut glass = surface(3, rect, Some(1));
        glass.absorbs = false;
        let overlay = surface(OWN, rect, Some(0));
        let behind = [overlay, glass, surface(VAULT, rect, Some(2))];
        assert!(reached(&behind, &[(10., 10.)]));

        let mut popover = surface(VAULT, rect, Some(0));
        popover.absorbs = false;
        let over = [popover, surface(2, rect, Some(1))];
        assert!(reached(&over, &[(10., 10.)]));
    }

    #[test]
    fn a_drag_is_refused_when_it_only_crosses_an_excluded_window() {
        let vault = surface(VAULT, [100., 100., 50., 50.], Some(1));
        let across = [(0., 120.), (300., 120.)];
        let apart = [(0., 0.), (300., 50.)];
        let corner = [(90., 160.), (160., 90.)];
        let around = [(0., 120.), (0., 300.), (300., 300.), (300., 120.)];
        let surfaces = [vault.clone()];
        assert!(!reached(&surfaces, &across[..1]) && !reached(&surfaces, &across[1..]));
        assert!(reached(&surfaces, &across));
        assert!(reached(&surfaces, &corner));
        assert!(!reached(&surfaces, &apart));
        assert!(!reached(&surfaces, &around));
        // A later leg of a path counts as well.
        assert!(reached(&surfaces, &[(0., 0.), (0., 120.), (300., 120.)]));
        // It only touches the outer edges.
        assert!(!reached(&surfaces, &[(150., 0.), (150., 300.)]));
        assert!(!reached(&surfaces, &[(200., 120.), (150., 120.)]));
    }

    #[test]
    fn a_drag_over_windows_that_cover_the_excluded_one_goes_ahead() {
        let vault = || surface(VAULT, [100., 100., 50., 50.], Some(2));
        let whole = surface(2, [90., 90., 80., 80.], Some(0));
        let left = surface(3, [0., 0., 125., 300.], Some(0));
        let right = surface(4, [125., 0., 200., 300.], Some(1));
        let across = [(0., 120.), (300., 120.)];
        assert!(!reached(&[whole, vault()], &across));
        assert!(!reached(&[left.clone(), right, vault()], &across));
        // Half of the vault still shows, if only for the last pixel.
        assert!(reached(&[left.clone(), vault()], &across));
        assert!(reached(&[left, vault()], &[(0., 120.), (125., 120.)]));
    }

    #[test]
    fn a_path_outside_the_desktop_bound_is_refused() {
        let surfaces = [surface(VAULT, [100., 100., 500., 300.], Some(0))];
        // Rounding once made this diagonal miss the window it crosses.
        let diagonal = [
            (-1.152921504606847e18, -7.72819161675759e17),
            (1.7293822569102715e18, 1.1592287425136387e18),
        ];
        let past = DESKTOP_LIMIT.next_up();
        for path in [
            &diagonal[..],
            &[(-1e308, 120.), (1e308, 120.)],
            &[(0., past)],
            &[(0., 0.), (-past, 0.)],
            &[(f64::NAN, 0.)],
        ] {
            let refusal = reaches_refused(&surfaces, OWN, path, |_| false).unwrap_err();
            assert!(refusal.is(RefusalCode::ExcludedAppBlocked), "{path:?}");
            assert!(
                refusal.to_string().contains("cannot be measured"),
                "{path:?}"
            );
        }
        let edge = [(-DESKTOP_LIMIT, 0.), (DESKTOP_LIMIT, 0.)];
        assert!(!reached(&surfaces, &edge));
        // The test alone does not miss it either.
        assert!(crosses(
            (diagonal[0], diagonal[1]),
            [100., 100., 600., 400.]
        ));
    }

    #[test]
    fn a_long_diagonal_drag_is_refused_where_it_barely_meets_the_vault() {
        let vault = [surface(VAULT, [100., 100., 50., 50.], Some(0))];
        // Through the top left corner only, far from both ends.
        let touching = [(-2_999_900., 7_000_100.), (3_000_100., -6_999_900.)];
        assert!(reached(&vault, &touching));
        let short = [(-2_999_901., 7_000_098.), (3_000_099., -6_999_902.)];
        assert!(!reached(&vault, &short));
        // Across the middle, at a slope no number holds exactly.
        let across = [(-9_000_000.1, -2_999_960.0), (9_000_000.7, 3_000_127.2)];
        assert!(reached(&vault, &across));
    }

    /// The front window only starts where the vault ends, however small that
    /// distance is next to the length of the drag.
    #[test]
    fn a_huge_drag_does_not_blur_the_vault_into_its_neighbour() {
        let surfaces = [
            surface(2, [600., 0., 100., 300.], Some(0)),
            surface(VAULT, [100., 0., 500., 300.], Some(1)),
        ];
        assert!(reached(&surfaces, &[(-1.6e7, 120.), (1.6e7, 120.)]));
    }

    #[test]
    fn a_surface_without_geometry_is_an_error() {
        let broken = surface(2, [0., 0., f64::NAN, 10.], Some(0));
        assert!(reaches_refused(&[broken], OWN, &[(1., 1.)], |_| true).is_err());
    }
}

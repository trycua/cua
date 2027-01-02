// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which window a click at a screen point would reach.

use super::*;
use cua_driver_core::desktop_state::Window;
use std::ops::ControlFlow::{self, Break, Continue};

/// Whether a window can receive a screen-point click at a point of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cover {
    /// On screen, holds the point, and no other interactive window covers it.
    Uncovered,
    /// A non-driver window intercepts the point or pass-through is unconfirmed.
    Covered(Window),
    /// The target is not on screen.
    TargetMissing,
    /// The target is on screen, but does not hold the point.
    PointOutsideTarget,
}

/// Result of probing for a same-app popup without a window list.
#[derive(Debug, Clone)]
pub(crate) enum TargetedPopupCheck {
    Clear,
    Covered(WindowDescription),
    FallbackRequired,
}

const MAX_POPUP_HIT_DEPTH: usize = 16;
/// Safety TTL for cached WindowServer connection-id -> POSIX pid mappings.
const CONNECTION_PID_CACHE_TTL: Duration = ON_SCREEN_CACHE_TTL;

#[derive(Clone, Copy)]
struct CachedConnectionPid {
    pid: i32,
    started_at: Instant,
}

#[derive(Default)]
struct ConnectionPidCache {
    all_generation: u64,
    clear_seq: u64,
    entries: HashMap<u32, CachedConnectionPid>,
}

fn connection_pid_cache() -> &'static Mutex<ConnectionPidCache> {
    static CACHE: OnceLock<Mutex<ConnectionPidCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(ConnectionPidCache::default()))
}

pub(super) fn clear_connection_pid_cache() {
    let mut guard = connection_pid_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.clear_seq = guard.clear_seq.wrapping_add(1);
    guard.entries.clear();
}

fn connection_pid_cached_with(
    cid: u32,
    cache: &Mutex<ConnectionPidCache>,
    current_all_generation: impl Fn() -> u64,
    now: impl FnOnce() -> Instant,
    lookup: impl FnOnce(u32) -> Option<i32>,
) -> Option<i32> {
    if cid == 0 {
        return None;
    }
    let gen_before = current_all_generation();
    let (clear_seq, cached) = {
        let mut guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.all_generation != gen_before {
            guard.entries.clear();
            guard.all_generation = gen_before;
        }
        (guard.clear_seq, guard.entries.get(&cid).copied())
    };
    let started_at = now();
    if let Some(entry) = cached {
        if started_at
            .checked_duration_since(entry.started_at)
            .is_some_and(|age| age < CONNECTION_PID_CACHE_TTL)
        {
            return Some(entry.pid);
        }
    }
    let pid = lookup(cid).filter(|&p| p > 0)?;
    if current_all_generation() != gen_before {
        return None;
    }
    let mut guard = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.clear_seq == clear_seq
        && guard.all_generation == gen_before
        && !guard
            .entries
            .get(&cid)
            .is_some_and(|existing| existing.started_at > started_at)
    {
        if guard.entries.len() >= CONNECTION_PID_CACHE_CAPACITY && !guard.entries.contains_key(&cid)
        {
            guard.entries.clear();
        }
        guard
            .entries
            .insert(cid, CachedConnectionPid { pid, started_at });
    }
    Some(pid)
}

fn cached_connection_pid(cid: u32) -> Option<i32> {
    connection_pid_cached_with(
        cid,
        connection_pid_cache(),
        cache::window_cache_all_generation,
        Instant::now,
        crate::input::skylight::connection_pid,
    )
}

/// `kCGDockWindowLevel`: the WindowServer layer of macOS's Dock backing window.
pub(crate) const DOCK_WINDOW_LAYER: i32 = 20;

/// True when WindowServer reports `window` on screen with strictly positive
/// alpha (`NaN` fails closed to `false`).
pub(crate) fn is_visible_window(window: &WindowDescription) -> bool {
    window.is_on_screen && window.alpha > 0.0
}

/// Check for a popup without scanning the window list. Only skip a description
/// for a driver overlay or a confirmed foreign owner. An inconclusive walk
/// requires [`same_app_surface_over_in`] over a full snapshot.
pub(crate) fn same_app_surface_over_targeted(
    pid: i32,
    target: u32,
    x: f64,
    y: f64,
) -> TargetedPopupCheck {
    let _ = cache::ensure_window_description_observers();
    same_app_surface_over_targeted_with(
        pid,
        target,
        (x, y),
        |below| crate::input::skylight::window_at_point_and_owner_below(x, y, below),
        cached_connection_pid,
        crate::cursor::overlay::is_overlay_window,
        describe_window,
    )
}

fn same_app_surface_over_targeted_with(
    pid: i32,
    target: u32,
    (x, y): (f64, f64),
    hit_below: impl FnMut(u32) -> Option<(u32, u32)>,
    mut owner_pid_for_connection: impl FnMut(u32) -> Option<i32>,
    is_overlay: impl Fn(u32) -> bool,
    mut describe: impl FnMut(u32) -> Option<WindowDescription>,
) -> TargetedPopupCheck {
    if !x.is_finite() || !y.is_finite() || target == kCGNullWindowID {
        return TargetedPopupCheck::FallbackRequired;
    }

    let mut seen = [kCGNullWindowID; MAX_POPUP_HIT_DEPTH];
    walk_hits(
        target,
        MAX_POPUP_HIT_DEPTH,
        hit_below,
        |depth, hit, owner| {
            if seen[..depth].contains(&hit) {
                return Break(TargetedPopupCheck::FallbackRequired);
            }
            seen[depth] = hit;
            if is_overlay(hit)
                || (owner != 0
                    && owner_pid_for_connection(owner).is_some_and(|p| p > 0 && p != pid))
            {
                return Continue(());
            }
            match describe(hit) {
                Some(window) if popup_candidate_at(&window, pid, x, y) => {
                    Break(TargetedPopupCheck::Covered(window))
                }
                Some(_) => Continue(()),
                None => Break(TargetedPopupCheck::FallbackRequired),
            }
        },
        TargetedPopupCheck::Clear,
        TargetedPopupCheck::FallbackRequired,
    )
}

/// Walk WindowServer hits from front to back. Only reaching the target proves
/// pass-through. The targeted check bounds the walk and remembers ids, while
/// a snapshot requires each hit to advance through its known z-order.
fn walk_hits<Owner, T>(
    target: u32,
    limit: usize,
    mut hit_below: impl FnMut(u32) -> Option<(u32, Owner)>,
    mut inspect: impl FnMut(usize, u32, Owner) -> ControlFlow<T>,
    clear: T,
    fallback: T,
) -> T {
    let mut below = kCGNullWindowID;
    for depth in 0..limit {
        let Some((hit, owner)) = hit_below(below).filter(|&(id, _)| id != kCGNullWindowID) else {
            break;
        };
        if hit == target {
            return clear;
        }
        if let Break(result) = inspect(depth, hit, owner) {
            return result;
        }
        below = hit;
    }
    fallback
}

/// Check a geometric candidate against actual mouse hits. SkyLight takes
/// global points directly and needs neither NSApp nor a main-queue round trip.
/// Unknown, repeated or out-of-order ids cannot prove pass-through.
fn hit_over(
    above: &[WindowDescription],
    target: u32,
    x: f64,
    y: f64,
    matches: impl Fn(&WindowDescription) -> bool,
    mut hit_below: impl FnMut(u32) -> Option<u32>,
) -> Option<&WindowDescription> {
    let fallback = above
        .iter()
        .find(|w| matches(w) && bounds_contain_point(&w.bounds, x, y))?;
    let mut remaining = above.iter();
    walk_hits(
        target,
        above.len() + 1,
        |below| hit_below(below).map(|id| (id, ())),
        |_, hit, ()| match remaining.find(|window| window.window_id == hit) {
            Some(window) if matches(window) => Break(Some(window)),
            Some(_) => Continue(()),
            None => Break(Some(fallback)),
        },
        None,
        Some(fallback),
    )
}

/// The popup or menu of `pid` drawn over `target` at screen point `(x, y)`,
/// if one is, from a front-to-back on-screen window list.
///
/// A background pointer event is routed to `target` by window number, so it
/// lands on `target` even where another window covers the point. For another
/// app's window, or a titled sibling window, that is the point of background
/// input. A popup or menu of the same app is different: the user sees it on
/// top (Chrome's omnibox dropdown, a context menu), and the click goes to the
/// window underneath it instead (issue #4242). Such a surface is untitled or
/// above the normal window layer.
pub(crate) fn same_app_surface_over_in(
    windows: &[WindowDescription],
    pid: i32,
    target: u32,
    x: f64,
    y: f64,
) -> Option<WindowDescription> {
    surface_over_in(windows, pid, target, x, y, |below| {
        crate::input::skylight::window_at_point_below(x, y, below)
    })
}

fn surface_over_in(
    windows: &[WindowDescription],
    pid: i32,
    target: u32,
    x: f64,
    y: f64,
    hit_below: impl FnMut(u32) -> Option<u32>,
) -> Option<WindowDescription> {
    let at = windows
        .iter()
        .position(|window| window.window_id == target)?;
    hit_over(
        &windows[..at],
        target,
        x,
        y,
        |w| {
            popup_candidate_at(w, pid, x, y)
                && (pid != std::process::id() as i32
                    || !crate::cursor::overlay::is_overlay_window(w.window_id))
        },
        hit_below,
    )
    .cloned()
}

fn popup_candidate_at(window: &WindowDescription, pid: i32, x: f64, y: f64) -> bool {
    let b = &window.bounds;
    window.pid == pid
        && is_visible_window(window)
        && (window.layer != 0 || window.title.trim().is_empty())
        && b.width >= 2.0
        && b.height >= 2.0
        && bounds_contain_point(b, x, y)
}

pub(crate) fn bounds_contain_point(bounds: &WindowBounds, x: f64, y: f64) -> bool {
    x.is_finite()
        && y.is_finite()
        && x >= bounds.x
        && x < bounds.x + bounds.width
        && y >= bounds.y
        && y < bounds.y + bounds.height
}

/// The front window of `pid` itself at a screen point, from a front-to-back on-screen window list.
/// A hit-test of the app answers for this one.
pub(crate) fn front_window_at(
    windows: &[WindowDescription],
    pid: i32,
    x: f64,
    y: f64,
) -> Option<u32> {
    windows
        .iter()
        .find(|w| w.pid == pid && is_visible_window(w) && bounds_contain_point(&w.bounds, x, y))
        .map(|window| window.window_id)
}

/// Foreground pointer input can be intercepted by any visible layer, including
/// panels and menus. Ignore the driver's own windows and click-through overlays.
pub(crate) fn window_covering(target: u32, x: f64, y: f64) -> Cover {
    covering_in(
        &on_screen_descriptions_shared(),
        target,
        x,
        y,
        std::process::id() as i32,
        |below| crate::input::skylight::window_at_point_below(x, y, below),
    )
}

/// Whether a real press at a point reaches window `target` of `pid`, or a
/// surface that belongs over it: a popup or menu of the same app, or a window
/// attached to it, such as a sheet. WindowServer's own hit-test decides, so the
/// answer follows a raise only once it has happened on screen.
pub(crate) fn press_cover(pid: i32, target: u32, x: f64, y: f64) -> Cover {
    press_cover_in(
        on_screen_descriptions_shared,
        (pid, target),
        (x, y),
        std::process::id() as i32,
        |below| crate::input::skylight::window_at_point_below(x, y, below),
        crate::input::skylight::window_parent_id,
    )
}

fn press_cover_in(
    windows: impl FnOnce() -> Arc<[WindowDescription]>,
    (pid, target): (i32, u32),
    (x, y): (f64, f64),
    own_pid: i32,
    mut hit_below: impl FnMut(u32) -> Option<u32>,
    parent_of: impl Fn(u32) -> Option<u32>,
) -> Cover {
    let hit = hit_below(kCGNullWindowID);
    if hit == Some(target) {
        return Cover::Uncovered;
    }
    let windows = windows();
    let belongs = |id: u32| {
        let popup = |w: &WindowDescription| w.window_id == id && popup_candidate_at(w, pid, x, y);
        windows.iter().any(popup) || attached_to(id, target, &parent_of)
    };
    if hit.is_some_and(&belongs) {
        return Cover::Uncovered;
    }
    match covering_in(&windows, target, x, y, own_pid, hit_below) {
        // A service can draw a sheet's content in a window of its own.
        Cover::Covered(by) if belongs(by.id as u32) => Cover::Uncovered,
        cover => cover,
    }
}

/// Whether window `id` hangs off `target`, as a sheet or a child window does.
fn attached_to(id: u32, target: u32, parent_of: impl Fn(u32) -> Option<u32>) -> bool {
    std::iter::successors(parent_of(id), |parent| parent_of(*parent))
        .take(MAX_POPUP_HIT_DEPTH)
        .any(|parent| parent == target)
}

/// Whether a point outside `target`'s frame can't be on a surface of its own
/// either: no popup or menu of `pid` and no window attached to `target` shows
/// there. A target that is not on screen hides its surfaces too, so nothing is
/// known before it comes forward.
pub(crate) fn outside_own_surfaces(pid: i32, target: u32, x: f64, y: f64) -> bool {
    outside_own_surfaces_in(
        &on_screen_descriptions_shared(),
        (pid, target),
        (x, y),
        crate::input::skylight::window_parent_id,
    )
}

fn outside_own_surfaces_in(
    windows: &[WindowDescription],
    (pid, target): (i32, u32),
    (x, y): (f64, f64),
    parent_of: impl Fn(u32) -> Option<u32>,
) -> bool {
    let shown = |w: &WindowDescription| w.window_id == target && w.is_on_screen;
    let own = |w: &WindowDescription| {
        popup_candidate_at(w, pid, x, y)
            || (is_visible_window(w)
                && bounds_contain_point(&w.bounds, x, y)
                && attached_to(w.window_id, target, &parent_of))
    };
    windows.iter().any(shown) && !windows.iter().any(own)
}

fn covering_in(
    windows: &[WindowDescription],
    target: u32,
    x: f64,
    y: f64,
    own_pid: i32,
    hit_below: impl FnMut(u32) -> Option<u32>,
) -> Cover {
    let Some(at) = windows
        .iter()
        .position(|window| window.window_id == target && window.is_on_screen)
    else {
        return Cover::TargetMissing;
    };
    if !bounds_contain_point(&windows[at].bounds, x, y) {
        return Cover::PointOutsideTarget;
    }
    match hit_over(
        &windows[..at],
        target,
        x,
        y,
        |w| w.pid != own_pid && is_visible_window(w),
        hit_below,
    ) {
        Some(cover) => Cover::Covered(Window {
            pid: cover.pid as u32,
            id: u64::from(cover.window_id),
        }),
        None => Cover::Uncovered,
    }
}

#[cfg(test)]
mod tests {
    use super::{super::tests::cover_window, *};

    fn covered_by(window: &WindowDescription) -> Cover {
        Cover::Covered(Window {
            pid: window.pid as u32,
            id: u64::from(window.window_id),
        })
    }

    /// A helper's element is the named window's only where no sibling lies in front.
    #[test]
    fn the_front_window_at_a_point_is_the_apps_own() {
        let small = |id, pid| fixture(id, pid, 0, [0.0, 0.0, 50.0, 50.0]);
        let clear = WindowDescription {
            alpha: 0.0,
            ..small(4, 42)
        };
        let main = fixture(7, 42, 0, [0.0, 0.0, 100.0, 100.0]);
        let windows = [small(5, 99), clear, small(6, 42), main];
        let at = |x| front_window_at(&windows, 42, x, 10.0);
        assert_eq!((at(10.0), at(60.0), at(100.0)), (Some(6), Some(7), None));
    }

    #[test]
    fn covering_reports_missing_target_and_out_of_bounds_points() {
        const OWN: i32 = 1;
        let off_screen = WindowDescription {
            is_on_screen: false,
            ..cover_window(8, 42, 0, 1.0, 0.0)
        };
        let empty = WindowDescription {
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 0.0,
                height: 100.0,
            },
            ..cover_window(9, 42, 0, 1.0, 0.0)
        };
        let windows = vec![cover_window(7, 42, 0, 1.0, 0.0), off_screen, empty];
        let check = |target, x, y| covering_in(&windows, target, x, y, OWN, no_hit_expected);
        assert_eq!(check(99, 50.0, 50.0), Cover::TargetMissing);
        assert_eq!(check(8, 50.0, 50.0), Cover::TargetMissing);
        assert_eq!(check(7, 0.0, 0.0), Cover::Uncovered);
        for (x, y) in [
            (-0.1, 50.0),
            (50.0, -0.1),
            (100.0, 50.0),
            (50.0, 100.0),
            (150.0, 50.0),
            (f64::NAN, 50.0),
            (50.0, f64::INFINITY),
        ] {
            assert_eq!(
                check(7, x, y),
                Cover::PointOutsideTarget,
                "point ({x}, {y})"
            );
        }
        assert_eq!(check(9, 0.0, 50.0), Cover::PointOutsideTarget);
    }

    #[test]
    fn a_press_reaches_its_window_only_once_nothing_foreign_is_over_it() {
        let titled = |id, pid| WindowDescription {
            title: "Document".into(),
            ..cover_window(id, pid, 0, 1.0, 0.0)
        };
        let target = titled(7, 42);
        let menu = cover_window(8, 42, MENU_WINDOW_LAYER, 1.0, 0.0);
        let check = |over: &WindowDescription, hit: Option<u32>, parent: Option<(u32, u32)>| {
            press_cover_in(
                || Arc::from([over.clone(), target.clone()]),
                (42, 7),
                (50.0, 50.0),
                1,
                |_| hit,
                |id| parent.filter(|(child, _)| *child == id).map(|(_, of)| of),
            )
        };
        let (foreign, sibling) = (titled(3, 40), titled(9, 42));
        // Still behind another app's window, or another window of its own app.
        assert_eq!(check(&foreign, Some(3), None), covered_by(&foreign));
        assert_eq!(check(&sibling, Some(9), None), covered_by(&sibling));
        // Without an answer from WindowServer, the window list decides.
        assert_eq!(check(&foreign, None, None), covered_by(&foreign));
        // On top now, whatever an older list says.
        assert_eq!(check(&foreign, Some(7), None), Cover::Uncovered);
        // Its own menu, and a sheet attached to it, take the press.
        assert_eq!(check(&menu, Some(8), None), Cover::Uncovered);
        assert_eq!(check(&sibling, Some(9), Some((9, 7))), Cover::Uncovered);
        assert_eq!(check(&sibling, Some(99), Some((9, 7))), Cover::Uncovered);
        assert_eq!(
            check(&sibling, Some(9), Some((9, 6))),
            covered_by(&sibling),
            "attached to another window"
        );
    }

    #[test]
    fn a_point_outside_the_target_counts_only_on_a_surface_of_its_own() {
        let titled = |id, pid, x| WindowDescription {
            title: "Document".into(),
            ..cover_window(id, pid, 0, 1.0, x)
        };
        let target = titled(7, 42, 0.0);
        let outside = |beside: &WindowDescription, parent: Option<(u32, u32)>| {
            outside_own_surfaces_in(
                &[beside.clone(), target.clone()],
                (42, 7),
                (150.0, 50.0),
                |id| parent.filter(|(child, _)| *child == id).map(|(_, of)| of),
            )
        };
        // Another app's window, or another document of the same app.
        assert!(outside(&titled(3, 40, 100.0), None));
        assert!(outside(&titled(9, 42, 100.0), None));
        assert!(outside(&titled(9, 42, 100.0), Some((9, 6))));
        // Its own menu reaches past the frame, and so does an attached window.
        let menu = cover_window(8, 42, MENU_WINDOW_LAYER, 1.0, 100.0);
        assert!(!outside(&menu, None));
        assert!(!outside(&titled(9, 42, 100.0), Some((9, 7))));
        // They count only at the point, and only while they show.
        assert!(outside(
            &cover_window(8, 42, MENU_WINDOW_LAYER, 1.0, 300.0),
            None
        ));
        assert!(outside(
            &cover_window(8, 42, MENU_WINDOW_LAYER, 0.0, 100.0),
            None
        ));
        // Nothing is known about the surfaces of a target that is not shown.
        let away = WindowDescription {
            is_on_screen: false,
            ..target.clone()
        };
        let unknown = outside_own_surfaces_in(&[away], (42, 7), (150.0, 50.0), |_| None);
        assert!(!unknown);
    }

    #[test]
    fn covering_ignores_own_transparent_off_screen_and_behind_windows_without_hit_testing() {
        const OWN: i32 = 1;
        let off_screen = WindowDescription {
            is_on_screen: false,
            ..cover_window(4, 35, 25, 1.0, 0.0)
        };
        let windows = vec![
            cover_window(2, OWN, 25, 1.0, 0.0),
            cover_window(3, 30, 8, 0.0, 0.0),
            cover_window(11, 31, 8, -0.5, 0.0),
            cover_window(12, 32, 8, f64::NAN, 0.0),
            off_screen,
            cover_window(5, 40, 0, 1.0, 60.0),
            cover_window(7, 42, 0, 1.0, 0.0),
            cover_window(8, 50, 0, 1.0, 0.0),
        ];

        assert_eq!(
            covering_in(&windows, 7, 50., 50., OWN, no_hit_expected),
            Cover::Uncovered
        );
    }

    fn no_hit_expected(_: u32) -> Option<u32> {
        panic!("no hit-test without a geometric candidate")
    }

    #[test]
    fn interactive_windows_on_any_layer_cover_but_dimmers_and_driver_overlays_do_not() {
        let overlay = cover_window(1, 1, 25, 1.0, 0.);
        let dimmer = cover_window(2, 20, 21, 0.3, 0.);
        let target = cover_window(7, 42, 0, 1.0, 0.);
        for layer in [
            0,
            3,
            MODAL_PANEL_LAYER,
            DOCK_WINDOW_LAYER,
            25,
            MENU_WINDOW_LAYER,
        ] {
            let interactive = cover_window(3, 40, layer, 1.0, 0.);
            let windows = [
                overlay.clone(),
                dimmer.clone(),
                interactive.clone(),
                target.clone(),
            ];
            for (hit, expected) in [(7, Cover::Uncovered), (3, covered_by(&interactive))] {
                assert_eq!(
                    covering_in(&windows, 7, 50., 50., 1, |below| match below {
                        0 => Some(1),
                        1 => Some(hit),
                        _ => panic!("unexpected boundary {below}"),
                    }),
                    expected
                );
            }
        }
    }

    #[test]
    fn accessory_windows_can_be_targets_and_only_windows_above_them_count() {
        for layer in [DOCK_WINDOW_LAYER, 25, MENU_WINDOW_LAYER] {
            let target = cover_window(7, 42, layer, 1.0, 0.);
            let behind = cover_window(8, 40, 0, 1.0, 0.);
            let front = cover_window(9, 42, MENU_WINDOW_LAYER, 1.0, 0.);
            let windows = [front.clone(), target, behind];
            assert_eq!(
                covering_in(&windows[1..], 7, 50., 50., 1, no_hit_expected),
                Cover::Uncovered
            );
            assert_eq!(
                covering_in(&windows, 7, 50., 50., 1, |_| Some(9)),
                covered_by(&front)
            );
        }
    }

    #[test]
    fn inconclusive_hits_keep_the_frontmost_geometric_cover() {
        let dimmer = cover_window(3, 20, 21, 0.3, 0.);
        let windows = [
            cover_window(1, 1, 25, 1., 0.),
            cover_window(2, 1, 25, 1., 0.),
            dimmer.clone(),
            cover_window(7, 42, 0, 1., 0.),
            cover_window(8, 40, 0, 1., 0.),
        ];
        for hit in [None, Some(0), Some(1), Some(2), Some(8), Some(999)] {
            assert_eq!(
                covering_in(&windows, 7, 50., 50., 1, |below| match below {
                    0 => Some(2),
                    2 => hit,
                    _ => panic!("unexpected boundary {below}"),
                }),
                covered_by(&dimmer)
            );
        }
    }

    #[test]
    fn a_snapshot_can_confirm_pass_through_beyond_the_targeted_depth_limit() {
        let mut windows: Vec<_> = (1..=20).map(|id| cover_window(id, 1, 25, 1., 0.)).collect();
        windows.push(cover_window(21, 20, 21, 0.5, 0.));
        windows.push(cover_window(22, 42, 0, 1., 0.));
        assert_eq!(
            covering_in(&windows, 22, 50., 50., 1, |below| Some(if below == 20 {
                22
            } else {
                below + 1
            })),
            Cover::Uncovered
        );
    }

    fn surface(id: u32, pid: i32, title: &str, layer: i32, x: f64, y: f64) -> WindowDescription {
        WindowDescription {
            title: title.into(),
            ..fixture(id, pid, layer, [x, y, 200., 100.])
        }
    }

    fn chrome_main() -> WindowDescription {
        WindowDescription {
            title: "Issue 4242".into(),
            ..fixture(10, 42, 0, [0., 0., 1200., 900.])
        }
    }

    #[test]
    fn an_untitled_same_app_popup_covers_the_point_under_it() {
        // The omnibox dropdown: an untitled layer-0 window of Chrome's pid.
        let popup = surface(11, 42, "", 0, 100., 50.);
        let windows = [popup.clone(), chrome_main()];
        assert_eq!(
            surface_over_in(&windows, 42, 10, 150., 80., |_| Some(11)),
            Some(popup)
        );
        // Outside the popup the main window is on top.
        assert_eq!(
            surface_over_in(&windows, 42, 10, 150., 400., no_hit_expected),
            None
        );
    }

    #[test]
    fn a_same_app_menu_window_covers_the_point_under_it() {
        // A context menu sits at kCGPopUpMenuWindowLevel and keeps its title empty.
        let menu = surface(12, 42, "", MENU_WINDOW_LAYER, 300., 60.);
        let windows = [menu.clone(), chrome_main()];
        assert_eq!(
            surface_over_in(&windows, 42, 10, 310., 70., |_| Some(12)),
            Some(menu)
        );
    }

    #[test]
    fn only_surfaces_in_front_of_the_target_and_of_its_app_count() {
        let behind = surface(11, 42, "", 0, 100., 50.);
        assert_eq!(
            surface_over_in(&[chrome_main(), behind], 42, 10, 150., 80., no_hit_expected),
            None,
            "a popup behind the target does not cover it"
        );
        let other_app = surface(20, 99, "", MENU_WINDOW_LAYER, 100., 50.);
        assert_eq!(
            surface_over_in(
                &[other_app, chrome_main()],
                42,
                10,
                150.,
                80.,
                no_hit_expected
            ),
            None,
            "another app's window is what background input routes past"
        );
        let sibling = surface(13, 42, "Second document", 0, 100., 50.);
        assert_eq!(
            surface_over_in(
                &[sibling, chrome_main()],
                42,
                10,
                150.,
                80.,
                no_hit_expected
            ),
            None,
            "a titled sibling window is a target of its own, not a popup"
        );
        assert_eq!(
            surface_over_in(&[chrome_main()], 42, 99, 150., 80., no_hit_expected),
            None,
            "a target that is not on screen has nothing over it"
        );
    }

    #[test]
    fn popup_hits_skip_foreign_windows_and_fail_closed_on_inconsistent_results() {
        let windows = [
            surface(11, 42, "", MENU_WINDOW_LAYER, 100., 50.),
            surface(20, 99, "Other app", 0, 100., 50.),
            surface(12, 42, "", 0, 100., 50.),
            chrome_main(),
            surface(21, 99, "Behind", 0, 100., 50.),
        ];
        assert_eq!(
            surface_over_in(&windows, 42, 10, 150., 80., |_| None),
            Some(windows[0].clone())
        );
        for (hit, expected) in [
            (Some(10), None),
            (Some(12), Some(12)),
            (None, Some(11)),
            (Some(20), Some(11)),
            (Some(21), Some(11)),
            (Some(999), Some(11)),
        ] {
            let cover = surface_over_in(&windows, 42, 10, 150., 80., |below| match below {
                0 => Some(20),
                20 => hit,
                _ => panic!("unexpected boundary {below}"),
            });
            assert_eq!(cover.map(|window| window.window_id), expected);
        }
    }

    #[test]
    fn invisible_or_degenerate_surfaces_do_not_cover_the_point() {
        let transparent = WindowDescription {
            alpha: 0.0,
            ..surface(11, 42, "", 0, 100., 50.)
        };
        let helper = WindowDescription {
            bounds: WindowBounds {
                x: 150.,
                y: 80.,
                width: 1.,
                height: 1.,
            },
            ..surface(12, 42, "", 0, 0., 0.)
        };
        assert_eq!(
            surface_over_in(
                &[transparent, helper, chrome_main()],
                42,
                10,
                150.,
                80.,
                no_hit_expected
            ),
            None
        );
    }

    #[test]
    fn targeted_check_stops_at_target_or_popup_and_skips_driver_overlays() {
        // Immediate target hit -> Clear with zero describe calls.
        assert!(matches!(
            same_app_surface_over_targeted_with(
                42,
                10,
                (50.0, 50.0),
                |below| (below == 0).then_some((10, 0)),
                |_| panic!("must not resolve owner for target hit"),
                |_| false,
                |_| panic!("must not describe target on immediate hit"),
            ),
            TargetedPopupCheck::Clear
        ));

        // Same-app popup above target -> Covered(popup), stops before target.
        let popup = surface(20, 42, "", 101, 0., 0.);
        let mut described = Vec::new();
        let res = same_app_surface_over_targeted_with(
            42,
            10,
            (50.0, 50.0),
            |below| match below {
                0 => Some((20, 0)),
                20 => panic!("must stop before target once popup is found"),
                _ => None,
            },
            |_| None,
            |_| false,
            |id| {
                described.push(id);
                (id == 20).then(|| popup.clone())
            },
        );
        assert!(matches!(res, TargetedPopupCheck::Covered(w) if w.window_id == 20));
        assert_eq!(described, vec![20]);

        // Overlay (skipped without describe), foreign window, and same-app titled
        // layer-0 sibling above target -> Clear.
        let mut described = Vec::new();
        let res = same_app_surface_over_targeted_with(
            42,
            10,
            (50.0, 50.0),
            |below| match below {
                0 => Some((90, 0)),
                90 => Some((91, 0)),
                91 => Some((92, 0)),
                92 => Some((10, 0)),
                _ => None,
            },
            |_| None,
            |id| id == 90,
            |id| {
                described.push(id);
                match id {
                    91 => Some(surface(91, 99, "", 101, 0., 0.)),
                    92 => Some(surface(92, 42, "Titled Sibling", 0, 0., 0.)),
                    _ => None,
                }
            },
        );
        assert!(matches!(res, TargetedPopupCheck::Clear));
        assert_eq!(described, vec![91, 92]);
    }

    #[test]
    fn targeted_check_falls_back_on_invalid_input_missing_hits_or_missing_descriptions() {
        for (target, x, hit) in [
            (0, 50., Some(10)),
            (10, f64::NAN, Some(10)),
            (10, 50., None),
            (10, 50., Some(0)),
            (10, 50., Some(50)),
        ] {
            assert!(matches!(
                same_app_surface_over_targeted_with(
                    42,
                    target,
                    (x, 50.),
                    |_| hit.map(|id| (id, 0)),
                    |_| None,
                    |_| false,
                    |_| None,
                ),
                TargetedPopupCheck::FallbackRequired
            ));
        }
    }

    #[test]
    fn targeted_check_skips_only_confirmed_foreign_owners() {
        let mut described = Vec::new();
        let mut resolved = Vec::new();
        let res = same_app_surface_over_targeted_with(
            42,
            10,
            (50.0, 50.0),
            |below| match below {
                0 => Some((91, 500)),
                91 => Some((92, 501)),
                92 => Some((93, 502)),
                93 => Some((94, 0)),
                94 => Some((95, 503)),
                95 => Some((10, 501)),
                _ => None,
            },
            |cid| {
                resolved.push(cid);
                match cid {
                    500 => Some(99),
                    501 => Some(42),
                    502 => None,
                    503 => Some(-1),
                    _ => None,
                }
            },
            |_| false,
            |id| {
                described.push(id);
                match id {
                    91 => panic!("must skip describe for foreign out_owner pid"),
                    92 => Some(surface(92, 42, "Titled Sibling", 0, 0., 0.)),
                    93..=95 => Some(surface(id, 99, "", 101, 0., 0.)),
                    _ => None,
                }
            },
        );
        assert!(matches!(res, TargetedPopupCheck::Clear));
        assert_eq!(resolved, vec![500, 501, 502, 503]);
        assert_eq!(described, vec![92, 93, 94, 95]);
    }

    #[test]
    fn targeted_check_stops_at_a_cycle_or_the_depth_limit_even_for_foreign_hits() {
        let mut hits = [50, 51, 50, 10].into_iter();
        assert!(matches!(
            same_app_surface_over_targeted_with(
                42,
                10,
                (50.0, 50.0),
                |_| hits.next().map(|id| (id, 500)),
                |_| Some(99),
                |_| false,
                |_| panic!("must not describe duplicate foreign window"),
            ),
            TargetedPopupCheck::FallbackRequired
        ));
        assert_eq!(hits.next(), Some(10));
        let mut hits = 0;
        assert!(matches!(
            same_app_surface_over_targeted_with(
                42,
                999,
                (50.0, 50.0),
                |below| {
                    hits += 1;
                    Some((below + 1, 500))
                },
                |_| Some(99),
                |_| false,
                |_| panic!("must not describe foreign windows before depth cap"),
            ),
            TargetedPopupCheck::FallbackRequired
        ));
        assert_eq!(hits, MAX_POPUP_HIT_DEPTH);
    }

    #[test]
    fn connection_pid_cache_rejects_invalid_expired_and_stale_lookups() {
        use std::cell::Cell;
        assert_eq!(CONNECTION_PID_CACHE_TTL, Duration::from_secs(2));
        let cache = Mutex::new(ConnectionPidCache::default());
        let generation = Cell::new(1u64);
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let query = |id, lookup: &dyn Fn(u32) -> Option<i32>| {
            connection_pid_cached_with(
                id,
                &cache,
                || generation.get(),
                || {
                    assert!(cache.try_lock().is_ok());
                    clock.get()
                },
                lookup,
            )
        };
        let unexpected = |_| panic!("unexpected connection lookup");
        assert_eq!(query(0, &unexpected), None);
        assert_eq!(query(500, &|_| None), None);
        assert_eq!(query(500, &|_| Some(0)), None);
        assert_eq!(
            query(500, &|_| {
                clock.set(t0 + Duration::from_millis(1500));
                Some(99)
            }),
            Some(99)
        );
        clock.set(t0 + CONNECTION_PID_CACHE_TTL - Duration::from_millis(1));
        assert_eq!(query(500, &unexpected), Some(99));
        clock.set(t0 + CONNECTION_PID_CACHE_TTL);
        assert_eq!(query(500, &|_| Some(199)), Some(199));

        // A clock reversal forces a lookup, but cannot replace the newer entry.
        clock.set(t0);
        assert_eq!(query(500, &|_| Some(299)), Some(299));
        clock.set(t0 + CONNECTION_PID_CACHE_TTL);
        assert_eq!(query(500, &unexpected), Some(199));

        for cid in 1..=CONNECTION_PID_CACHE_CAPACITY as u32 {
            assert_eq!(query(cid, &|_| Some(100)), Some(100));
        }
        assert!(cache.lock().unwrap().entries.len() <= CONNECTION_PID_CACHE_CAPACITY);
        assert_eq!(
            query(503, &|_| {
                generation.set(2);
                Some(102)
            }),
            None
        );
        assert_eq!(query(503, &|_| Some(103)), Some(103));
        generation.set(3);
        assert_eq!(query(503, &|_| Some(104)), Some(104));

        // Clearing during a lookup must not repopulate the cache with its result.
        assert_eq!(
            query(504, &|_| {
                cache.lock().unwrap().clear_seq += 1;
                Some(105)
            }),
            Some(105)
        );
        assert_eq!(query(504, &|_| Some(106)), Some(106));
    }
}

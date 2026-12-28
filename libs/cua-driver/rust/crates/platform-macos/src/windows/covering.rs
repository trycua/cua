// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which window a click at a screen point would reach.

use super::*;
use cua_driver_core::desktop_state::Window;

/// Whether a window can receive a screen-point click at a point of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cover {
    /// On screen, holds the point, and no other interactive window covers it.
    Uncovered,
    /// This other window, not the driver's, is in front and would receive the
    /// click (or pass-through could not be confirmed).
    Covered(Window),
    /// The target is not on screen.
    TargetMissing,
    /// The target is on screen, but does not hold the point.
    PointOutsideTarget,
}

/// What the windows above a target at one point are.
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

#[allow(clippy::too_many_arguments)]
fn connection_pid_cached_with(
    cid: u32,
    cache: &Mutex<ConnectionPidCache>,
    capacity: usize,
    ttl: Duration,
    current_all_generation: impl Fn() -> u64,
    now: impl Fn() -> Instant,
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
    if let Some(entry) = cached {
        if now()
            .checked_duration_since(entry.started_at)
            .is_some_and(|age| age < ttl)
        {
            return Some(entry.pid);
        }
    }
    let started_at = now();
    let pid = lookup(cid).filter(|&p| p > 0)?;
    if current_all_generation() != gen_before {
        return None;
    }
    if capacity > 0 && !ttl.is_zero() {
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
            if guard.entries.len() >= capacity && !guard.entries.contains_key(&cid) {
                guard.entries.clear();
            }
            guard
                .entries
                .insert(cid, CachedConnectionPid { pid, started_at });
        }
    }
    Some(pid)
}

fn cached_connection_pid(cid: u32) -> Option<i32> {
    connection_pid_cached_with(
        cid,
        connection_pid_cache(),
        CONNECTION_PID_CACHE_CAPACITY,
        CONNECTION_PID_CACHE_TTL,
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

/// Check whether an interactive same-app popup or menu sits above `target` at
/// `(x, y)` using `SLSFindWindowAndOwner` and targeted `describe_window` only
/// for intervening windows above `target`. Skips `describe_window` when the
/// reported owner connection resolves cleanly to a different positive pid, and
/// fails closed to `describe_window` when the owner connection is `0` or
/// cannot be resolved. Returns [`TargetedPopupCheck::FallbackRequired`]
/// whenever hit-testing is unavailable, repeats an id, hits the depth cap, or
/// fails to reach `target`, so callers fail closed to
/// [`same_app_surface_over_in`] over a full scan.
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
        x,
        y,
        crate::session::has_graphic_access(),
        |below| crate::input::skylight::window_at_point_and_owner_below(x, y, below),
        cached_connection_pid,
        crate::cursor::overlay::is_overlay_window,
        describe_window,
    )
}

#[allow(clippy::too_many_arguments)]
fn same_app_surface_over_targeted_with(
    pid: i32,
    target: u32,
    x: f64,
    y: f64,
    has_graphic_access: bool,
    mut hit_below: impl FnMut(u32) -> Option<(u32, u32)>,
    mut owner_pid_for_connection: impl FnMut(u32) -> Option<i32>,
    is_overlay: impl Fn(u32) -> bool,
    mut describe: impl FnMut(u32) -> Option<WindowDescription>,
) -> TargetedPopupCheck {
    if !has_graphic_access || !x.is_finite() || !y.is_finite() || target == kCGNullWindowID {
        return TargetedPopupCheck::FallbackRequired;
    }
    let mut seen = [kCGNullWindowID; MAX_POPUP_HIT_DEPTH];
    let mut below = kCGNullWindowID;
    for depth in 0..MAX_POPUP_HIT_DEPTH {
        let Some((hit, out_owner)) = hit_below(below).filter(|&(id, _)| id != kCGNullWindowID)
        else {
            return TargetedPopupCheck::FallbackRequired;
        };
        if seen[..depth].contains(&hit) {
            return TargetedPopupCheck::FallbackRequired;
        }
        seen[depth] = hit;
        if hit == target {
            return TargetedPopupCheck::Clear;
        }
        if is_overlay(hit) {
            below = hit;
            continue;
        }
        if out_owner != 0 {
            if let Some(owner_pid) = owner_pid_for_connection(out_owner) {
                if owner_pid > 0 && owner_pid != pid {
                    below = hit;
                    continue;
                }
            }
        }
        let Some(desc) = describe(hit) else {
            return TargetedPopupCheck::FallbackRequired;
        };
        if popup_candidate_at(&desc, pid, x, y) {
            return TargetedPopupCheck::Covered(desc);
        }
        below = hit;
    }
    TargetedPopupCheck::FallbackRequired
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
    same_app_surface_over_in_with(
        windows,
        pid,
        target,
        x,
        y,
        crate::session::has_graphic_access,
        || appkit_mouse_hit(windows, pid, target, x, y),
        |below| crate::input::skylight::window_at_point_below(x, y, below),
    )
}

#[allow(clippy::too_many_arguments)]
fn same_app_surface_over_in_with(
    windows: &[WindowDescription],
    pid: i32,
    target: u32,
    x: f64,
    y: f64,
    has_graphic_access: impl FnOnce() -> bool,
    run_appkit: impl FnOnce() -> Option<Option<WindowDescription>>,
    skylight_hit_below: impl FnMut(u32) -> Option<u32>,
) -> Option<WindowDescription> {
    let fallback = surface_over_in(windows, pid, target, x, y)?;
    resolve_hit_over(
        windows,
        HitProbe {
            target,
            has_graphic_access: has_graphic_access(),
        },
        fallback,
        |window| popup_candidate_at(window, pid, x, y),
        run_appkit,
        skylight_hit_below,
    )
}

#[cfg(test)]
#[derive(Clone, Copy)]
struct PopupProbe {
    pid: i32,
    target: u32,
    x: f64,
    y: f64,
    has_graphic_access: bool,
}

#[derive(Clone, Copy)]
struct HitProbe {
    target: u32,
    has_graphic_access: bool,
}

#[derive(Clone, Copy)]
struct CoverProbe {
    target: u32,
    x: f64,
    y: f64,
    own_pid: i32,
    has_graphic_access: bool,
}

/// Confirm whether a geometric candidate above `target` actually receives a
/// mouse hit, preferring AppKit's public hit-test when available, falling back
/// to SkyLight's thread-safe hit-test when AppKit cannot run (e.g. no `NSApp`
/// or no pumped main queue), and failing closed to `fallback` whenever
/// hit-testing cannot confirm pass-through.
fn resolve_hit_over(
    windows: &[WindowDescription],
    probe: HitProbe,
    fallback: WindowDescription,
    matches: impl Fn(&WindowDescription) -> bool,
    run_appkit: impl FnOnce() -> Option<Option<WindowDescription>>,
    mut skylight_hit_below: impl FnMut(u32) -> Option<u32>,
) -> Option<WindowDescription> {
    if !probe.has_graphic_access {
        return Some(fallback);
    }
    let hit = match run_appkit() {
        Some(result) => result,
        None => {
            mouse_hit_matching(windows, probe.target, matches, &mut skylight_hit_below).cloned()
        }
    }
    .unwrap_or(fallback);
    (hit.window_id != probe.target).then_some(hit)
}

/// Resolve [`same_app_surface_over`] against a snapshot, preferring AppKit's
/// public mouse hit-test when available, falling back to SkyLight's
/// thread-safe hit-test when AppKit cannot run (e.g. no `NSApp` or no pumped
/// main queue), and failing closed to the geometric popup candidate whenever
/// hit-testing cannot confirm pass-through.
#[cfg(test)]
fn resolve_surface_over(
    windows: &[WindowDescription],
    probe: PopupProbe,
    run_appkit: impl FnOnce() -> Option<Option<WindowDescription>>,
    skylight_hit_below: impl FnMut(u32) -> Option<u32>,
) -> Option<WindowDescription> {
    same_app_surface_over_in_with(
        windows,
        probe.pid,
        probe.target,
        probe.x,
        probe.y,
        || probe.has_graphic_access,
        run_appkit,
        skylight_hit_below,
    )
}

/// Run AppKit's `windowNumberAtPoint:belowWindowWithWindowNumber:` only when
/// `NSApp` is initialized (it returns 0 otherwise) and the main thread can
/// execute it without stalling on an unpumped queue.
///
/// Returns `None` when AppKit was skipped or timed out, and `Some(result)`
/// when AppKit actually executed.
fn appkit_mouse_hit(
    windows: &[WindowDescription],
    pid: i32,
    target: u32,
    x: f64,
    y: f64,
) -> Option<Option<WindowDescription>> {
    appkit_mouse_hit_matching(windows, target, x, y, move |window| {
        popup_candidate_at(window, pid, x, y)
    })
}

fn appkit_mouse_hit_matching(
    windows: &[WindowDescription],
    target: u32,
    x: f64,
    y: f64,
    matches: impl Fn(&WindowDescription) -> bool + Send + 'static,
) -> Option<Option<WindowDescription>> {
    if !crate::ax::main_thread::can_run_appkit_on_main_thread() {
        return None;
    }
    if let Some(mtm) = objc2_foundation::MainThreadMarker::new() {
        return Some(appkit_mouse_hit_on_main(
            windows, target, x, y, mtm, &matches,
        ));
    }
    let Some(at) = windows.iter().position(|window| window.window_id == target) else {
        return Some(None);
    };
    let snapshot = windows[..=at].to_vec();
    // The selector runs in the driver process, regardless of the hit window's owner.
    crate::ax::main_thread::run_ax_mutation(
        std::process::id() as i32,
        std::time::Duration::from_millis(100),
        move || {
            let mtm = objc2_foundation::MainThreadMarker::new()?;
            appkit_mouse_hit_on_main(&snapshot, target, x, y, mtm, &matches)
        },
    )
    .ok()
}

fn appkit_mouse_hit_on_main(
    windows: &[WindowDescription],
    target: u32,
    x: f64,
    y: f64,
    mtm: objc2_foundation::MainThreadMarker,
    matches: impl Fn(&WindowDescription) -> bool,
) -> Option<WindowDescription> {
    use core_graphics::display::CGDisplay;
    use objc2_app_kit::NSWindow;
    use objc2_foundation::NSPoint;

    let height = CGDisplay::main().bounds().size.height;
    if !height.is_finite() || height <= 0.0 {
        return None;
    }
    // Both coordinate spaces use global points, with opposite y axes.
    let point = NSPoint::new(x, height - y);
    mouse_hit_matching(windows, target, matches, |below| {
        // SAFETY: the marker proves this runs on the AppKit main thread.
        let number = unsafe {
            NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(point, below as isize, mtm)
        };
        u32::try_from(number)
            .ok()
            .filter(|&id| id != kCGNullWindowID)
    })
    .cloned()
}

/// The first geometric popup candidate in a front-to-back on-screen window list.
fn surface_over_in(
    windows: &[WindowDescription],
    pid: i32,
    target: u32,
    x: f64,
    y: f64,
) -> Option<WindowDescription> {
    let above = windows
        .iter()
        .position(|window| window.window_id == target)?;
    windows[..above]
        .iter()
        .find(|window| popup_candidate_at(window, pid, x, y))
        .cloned()
}

fn popup_candidate_at(window: &WindowDescription, pid: i32, x: f64, y: f64) -> bool {
    let b = &window.bounds;
    window.pid == pid
        && is_visible_window(window)
        && (window.layer != 0 || window.title.trim().is_empty())
        && b.width >= 2.0
        && b.height >= 2.0
        && x >= b.x
        && x < b.x + b.width
        && y >= b.y
        && y < b.y + b.height
}

/// Confirm `target` or a window matching `matches` using mouse hits in the
/// snapshot's front-to-back z-order.
fn mouse_hit_matching(
    windows: &[WindowDescription],
    target: u32,
    matches: impl Fn(&WindowDescription) -> bool,
    mut hit_below: impl FnMut(u32) -> Option<u32>,
) -> Option<&WindowDescription> {
    let at = windows
        .iter()
        .position(|window| window.window_id == target)?;
    let mut remaining = windows[..=at].iter();
    let mut below = kCGNullWindowID;
    loop {
        let hit = hit_below(below)?;
        let window = remaining.find(|window| window.window_id == hit)?;
        if hit == target || matches(window) {
            return Some(window);
        }
        // Keep searching below windows that are ignored for this check.
        below = hit;
    }
}

fn bounds_contain_point(bounds: &WindowBounds, x: f64, y: f64) -> bool {
    x.is_finite()
        && y.is_finite()
        && x >= bounds.x
        && x < bounds.x + bounds.width
        && y >= bounds.y
        && y < bounds.y + bounds.height
}

fn is_visible_other_window(window: &WindowDescription, own_pid: i32) -> bool {
    window.pid != own_pid && is_visible_window(window)
}

/// The frontmost visible window of another process at a point, from a
/// front-to-back list.
fn topmost_in(windows: &[WindowDescription], x: f64, y: f64, own_pid: i32) -> Option<u32> {
    windows
        .iter()
        .filter(|window| is_visible_other_window(window, own_pid))
        .find(|window| bounds_contain_point(&window.bounds, x, y))
        .map(|window| window.window_id)
}

/// Whether `target` is uncovered at screen point `(x, y)`.
///
/// Considers visible, non-driver windows in front of `target` on every layer
/// (including floating palettes, modal panels, alerts, and popup menus), and
/// uses AppKit/SkyLight mouse hit-testing to ignore click-through surfaces such
/// as screen dimmers and notification overlays. Fails closed when `target` is
/// missing, `(x, y)` is outside `target`'s bounds, or hit-testing cannot
/// confirm pass-through.
pub(crate) fn window_covering(target: u32, x: f64, y: f64) -> Cover {
    let windows = on_screen_descriptions();
    let own_pid = std::process::id() as i32;
    let probe = CoverProbe {
        target,
        x,
        y,
        own_pid,
        has_graphic_access: crate::session::has_graphic_access(),
    };
    covering_in(
        &windows,
        probe,
        || {
            appkit_mouse_hit_matching(&windows, target, x, y, move |window| {
                is_visible_other_window(window, own_pid)
            })
        },
        |below| crate::input::skylight::window_at_point_below(x, y, below),
    )
}

/// [`window_covering`] over a front-to-back on-screen window list.
fn covering_in(
    windows: &[WindowDescription],
    probe: CoverProbe,
    run_appkit: impl FnOnce() -> Option<Option<WindowDescription>>,
    skylight_hit_below: impl FnMut(u32) -> Option<u32>,
) -> Cover {
    let Some(at) = windows
        .iter()
        .position(|window| window.window_id == probe.target && window.is_on_screen)
    else {
        return Cover::TargetMissing;
    };
    if !bounds_contain_point(&windows[at].bounds, probe.x, probe.y) {
        return Cover::PointOutsideTarget;
    }
    let Some(front) = topmost_in(&windows[..at], probe.x, probe.y, probe.own_pid) else {
        return Cover::Uncovered;
    };
    let fallback = windows[..at]
        .iter()
        .find(|window| window.window_id == front)
        .expect("topmost_in returned an id from windows[..at]")
        .clone();
    match resolve_hit_over(
        &windows[..=at],
        HitProbe {
            target: probe.target,
            has_graphic_access: probe.has_graphic_access,
        },
        fallback,
        |window| is_visible_other_window(window, probe.own_pid),
        run_appkit,
        skylight_hit_below,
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
        let check = |target, x, y| {
            covering_in(
                &windows,
                CoverProbe {
                    target,
                    x,
                    y,
                    own_pid: OWN,
                    has_graphic_access: true,
                },
                || panic!("AppKit must not run when target is missing or point is outside"),
                |_| panic!("SkyLight must not run when target is missing or point is outside"),
            )
        };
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
        let cover = covering_in(
            &windows,
            CoverProbe {
                target: 7,
                x: 50.0,
                y: 50.0,
                own_pid: OWN,
                has_graphic_access: true,
            },
            || panic!("AppKit must not run without a geometric covering candidate"),
            |_| panic!("SkyLight must not run without a geometric covering candidate"),
        );
        assert_eq!(cover, Cover::Uncovered);
    }

    #[test]
    fn covering_detects_same_and_higher_layer_occluders_and_skips_click_through_overlays() {
        const OWN: i32 = 1;
        let own_overlay = cover_window(1, OWN, 25, 1.0, 0.0);
        let dimmer = cover_window(2, 20, 25, 0.3, 0.0);
        let floating = cover_window(3, 21, 3, 1.0, 0.0);
        let modal = cover_window(4, 42, MODAL_PANEL_LAYER, 1.0, 0.0);
        let popup = cover_window(5, 42, MENU_WINDOW_LAYER, 1.0, 0.0);
        let same_layer = cover_window(6, 40, 0, 1.0, 0.0);
        let target = cover_window(7, 42, 0, 1.0, 0.0);
        let behind = cover_window(8, 50, 0, 1.0, 0.0);
        let probe = CoverProbe {
            target: 7,
            x: 50.0,
            y: 50.0,
            own_pid: OWN,
            has_graphic_access: true,
        };

        // Higher-layer click-through dimmer passes through to target via AppKit or SkyLight.
        let with_dimmer = vec![dimmer.clone(), target.clone()];
        assert_eq!(
            covering_in(
                &with_dimmer,
                probe,
                || Some(Some(target.clone())),
                |_| panic!("SkyLight must not run after AppKit returned a result"),
            ),
            Cover::Uncovered
        );
        assert_eq!(
            covering_in(&with_dimmer, probe, || None, |_| Some(7)),
            Cover::Uncovered
        );

        // Real interactive windows on higher layers and the same layer are reported.
        for occluder in [&popup, &modal, &floating, &same_layer] {
            let windows = vec![dimmer.clone(), occluder.clone(), target.clone()];
            assert_eq!(
                covering_in(
                    &windows,
                    probe,
                    || Some(Some(occluder.clone())),
                    |_| panic!("SkyLight must not run after AppKit returned a result"),
                ),
                covered_by(occluder)
            );
            assert_eq!(
                covering_in(&windows, probe, || None, |_| Some(occluder.window_id)),
                covered_by(occluder)
            );
        }

        // Own-PID windows returned by hit-testing are stepped past until the real hit.
        let with_own = vec![
            own_overlay.clone(),
            dimmer.clone(),
            modal.clone(),
            target.clone(),
        ];
        assert_eq!(
            covering_in(
                &with_own,
                probe,
                || None,
                |below| match below {
                    0 => Some(1),
                    1 => Some(7),
                    _ => panic!("unexpected hit-test boundary {below}"),
                },
            ),
            Cover::Uncovered
        );
        assert_eq!(
            covering_in(
                &with_own,
                probe,
                || None,
                |below| match below {
                    0 => Some(1),
                    1 => Some(4),
                    _ => panic!("unexpected hit-test boundary {below}"),
                },
            ),
            covered_by(&modal)
        );

        // Fail closed when headless, when AppKit returns None, or when SkyLight is inconsistent.
        let headless = CoverProbe {
            has_graphic_access: false,
            ..probe
        };
        assert_eq!(
            covering_in(
                &with_own,
                headless,
                || panic!("AppKit must not run without graphic access"),
                |_| panic!("SkyLight must not run without graphic access"),
            ),
            covered_by(&dimmer)
        );
        assert_eq!(
            covering_in(
                &with_dimmer,
                probe,
                || Some(None),
                |_| panic!("SkyLight must not run after AppKit returned None"),
            ),
            covered_by(&dimmer)
        );
        let with_behind = vec![own_overlay, dimmer.clone(), target, behind];
        for inconsistent in [None, Some(1), Some(8), Some(999)] {
            assert_eq!(
                covering_in(
                    &with_behind,
                    probe,
                    || None,
                    |below| match below {
                        0 => Some(1),
                        1 => inconsistent,
                        _ => panic!("unexpected hit-test boundary {below}"),
                    },
                ),
                covered_by(&dimmer)
            );
        }

        // A popup target is covered only by windows in front of it, not behind it.
        let front_popup = cover_window(10, 42, MENU_WINDOW_LAYER, 1.0, 0.0);
        let popup_probe = CoverProbe { target: 5, ..probe };
        assert_eq!(
            covering_in(
                &[front_popup.clone(), popup, same_layer],
                popup_probe,
                || None,
                |_| Some(10),
            ),
            covered_by(&front_popup)
        );
    }

    fn surface(
        window_id: u32,
        pid: i32,
        title: &str,
        layer: i32,
        x: f64,
        y: f64,
    ) -> WindowDescription {
        WindowDescription {
            window_id,
            pid,
            app_name: "Google Chrome".into(),
            title: title.into(),
            bounds: WindowBounds {
                x,
                y,
                width: 200.,
                height: 100.,
            },
            layer,
            is_on_screen: true,
            alpha: 1.0,
        }
    }

    /// Chrome's main window at (0, 0), 1200 x 900.
    fn chrome_main() -> WindowDescription {
        WindowDescription {
            bounds: WindowBounds {
                x: 0.,
                y: 0.,
                width: 1200.,
                height: 900.,
            },
            ..surface(10, 42, "Issue 4242", 0, 0., 0.)
        }
    }

    #[test]
    fn an_untitled_same_app_popup_covers_the_point_under_it() {
        // The omnibox dropdown: an untitled layer-0 window of Chrome's pid.
        let popup = surface(11, 42, "", 0, 100., 50.);
        let windows = [popup.clone(), chrome_main()];
        assert_eq!(surface_over_in(&windows, 42, 10, 150., 80.), Some(popup));
        // Outside the popup the main window is on top.
        assert_eq!(surface_over_in(&windows, 42, 10, 150., 400.), None);
    }

    #[test]
    fn a_same_app_menu_window_covers_the_point_under_it() {
        // A context menu sits at kCGPopUpMenuWindowLevel and keeps its title empty.
        let menu = surface(12, 42, "", MENU_WINDOW_LAYER, 300., 60.);
        let windows = [menu.clone(), chrome_main()];
        assert_eq!(surface_over_in(&windows, 42, 10, 310., 70.), Some(menu));
    }

    #[test]
    fn only_surfaces_in_front_of_the_target_and_of_its_app_count() {
        let behind = surface(11, 42, "", 0, 100., 50.);
        assert_eq!(
            surface_over_in(&[chrome_main(), behind], 42, 10, 150., 80.),
            None,
            "a popup behind the target does not cover it"
        );
        let other_app = surface(20, 99, "", MENU_WINDOW_LAYER, 100., 50.);
        assert_eq!(
            surface_over_in(&[other_app, chrome_main()], 42, 10, 150., 80.),
            None,
            "another app's window is what background input routes past"
        );
        let sibling = surface(13, 42, "Second document", 0, 100., 50.);
        assert_eq!(
            surface_over_in(&[sibling, chrome_main()], 42, 10, 150., 80.),
            None,
            "a titled sibling window is a target of its own, not a popup"
        );
        assert_eq!(
            surface_over_in(&[chrome_main()], 42, 99, 150., 80.),
            None,
            "a target that is not on screen has nothing over it"
        );
    }

    #[test]
    fn mouse_hits_reach_the_target_or_a_menu_below_overlays() {
        let overlay = surface(11, 42, "", MENU_WINDOW_LAYER, 100., 50.);
        let other_app = surface(20, 99, "Other app", 0, 100., 50.);
        let menu = surface(12, 42, "", 0, 100., 50.);
        let windows = [overlay, other_app, menu, chrome_main()];
        for (first_hit, expected) in [(10, 10), (11, 11), (20, 10), (20, 12)] {
            let resolved = mouse_hit_in(&windows, 42, 10, 150., 80., |below| match below {
                0 => Some(first_hit),
                20 => Some(expected),
                _ => panic!("unexpected hit-test boundary {below}"),
            });
            assert_eq!(resolved.map(|window| window.window_id), Some(expected));
        }
    }

    #[test]
    fn absent_or_inconsistent_mouse_hits_do_not_confirm_pass_through() {
        let other_app = surface(20, 99, "Other app", 0, 100., 50.);
        let overlay = surface(11, 42, "", 0, 100., 50.);
        let behind = surface(21, 99, "Behind", 0, 100., 50.);
        let windows = [other_app, overlay, chrome_main(), behind];
        for unresolved in [None, Some(20), Some(21), Some(999)] {
            assert_eq!(
                mouse_hit_in(&windows, 42, 10, 150., 80., |below| match below {
                    0 => Some(20),
                    20 => unresolved,
                    _ => panic!("unexpected hit-test boundary {below}"),
                }),
                None
            );
        }
    }

    #[test]
    fn resolve_surface_over_guards_graphic_access_and_prefers_appkit_then_skylight() {
        let overlay = surface(11, 42, "", MENU_WINDOW_LAYER, 100., 50.);
        let menu = surface(12, 42, "", 0, 100., 50.);
        let target = chrome_main();
        let windows = [overlay.clone(), menu.clone(), target.clone()];
        let gui = PopupProbe {
            pid: 42,
            target: 10,
            x: 150.,
            y: 80.,
            has_graphic_access: true,
        };
        let headless = PopupProbe {
            has_graphic_access: false,
            ..gui
        };

        // Without graphic access, neither AppKit nor SkyLight runs; fail closed.
        let res = resolve_surface_over(
            &windows,
            headless,
            || panic!("AppKit must not run without graphic access"),
            |_| panic!("SkyLight must not run without graphic access"),
        );
        assert_eq!(res, Some(overlay.clone()));

        // No geometric popup candidate: neither backend runs.
        let outside = PopupProbe { y: 400., ..gui };
        let res = resolve_surface_over(
            &windows,
            outside,
            || panic!("AppKit must not run without a popup candidate"),
            |_| panic!("SkyLight must not run without a popup candidate"),
        );
        assert_eq!(res, None);

        // AppKit ran and hit target: allow click without calling SkyLight.
        let res = resolve_surface_over(
            &windows,
            gui,
            || Some(Some(target)),
            |_| panic!("SkyLight must not run after AppKit returned a result"),
        );
        assert_eq!(res, None);

        // AppKit ran and hit a real popup below the overlay: refuse with that popup.
        let res = resolve_surface_over(
            &windows,
            gui,
            || Some(Some(menu.clone())),
            |_| panic!("SkyLight must not run after AppKit returned a result"),
        );
        assert_eq!(res, Some(menu.clone()));

        // AppKit ran and could not confirm a consistent hit: fail closed without SkyLight.
        let res = resolve_surface_over(
            &windows,
            gui,
            || Some(None),
            |_| panic!("SkyLight must not run after AppKit ran and returned None"),
        );
        assert_eq!(res, Some(overlay.clone()));

        // AppKit unavailable (no NSApp / unpumped main queue / timed out):
        // SkyLight skips click-through overlays, reports real popups, or fails closed.
        assert_eq!(
            resolve_surface_over(&windows, gui, || None, |_| Some(10)),
            None
        );
        assert_eq!(
            resolve_surface_over(&windows, gui, || None, |_| Some(12)),
            Some(menu)
        );
        assert_eq!(
            resolve_surface_over(&windows, gui, || None, |_| None),
            Some(overlay)
        );
    }

    #[test]
    fn appkit_mouse_hit_skips_immediately_without_main_queue() {
        let overlay = surface(11, 42, "", MENU_WINDOW_LAYER, 100., 50.);
        let windows = vec![overlay, chrome_main()];
        let started = std::time::Instant::now();
        let hit = std::thread::spawn(move || appkit_mouse_hit(&windows, 42, 10, 150., 80.))
            .join()
            .unwrap();
        assert_eq!(hit, None);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(50),
            "must skip AppKit dispatch instead of stalling 100ms: {:?}",
            started.elapsed()
        );
        assert!(!crate::ax::main_thread::main_queue_stalled());
    }

    #[test]
    fn the_topmost_window_at_a_point_counts_floating_layers() {
        let panel = surface(20, 99, "", 3, 100., 50.);
        let overlay = surface(30, 7, "", 25, 100., 50.);
        let transparent = WindowDescription {
            alpha: 0.0,
            ..surface(22, 99, "", 0, 100., 50.)
        };
        let windows = [overlay, transparent, panel, chrome_main()];
        assert_eq!(topmost_in(&windows, 150., 80., 7), Some(20));
        assert_eq!(topmost_in(&windows, 150., 400., 7), Some(10));
        assert_eq!(topmost_in(&windows, 5000., 5000., 7), None);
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
            surface_over_in(&[transparent, helper, chrome_main()], 42, 10, 150., 80.),
            None
        );
    }

    #[test]
    fn same_app_surface_over_targeted_handles_clear_popup_skip_and_fallbacks() {
        let make = |id, pid, layer, title: &str| WindowDescription {
            window_id: id,
            pid,
            app_name: "App".into(),
            title: title.into(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            layer,
            is_on_screen: true,
            alpha: 1.0,
        };

        // Immediate target hit -> Clear with zero describe calls.
        assert!(matches!(
            same_app_surface_over_targeted_with(
                42,
                10,
                50.0,
                50.0,
                true,
                |below| (below == 0).then_some((10, 0)),
                |_| panic!("must not resolve owner for target hit"),
                |_| false,
                |_| panic!("must not describe target on immediate hit"),
            ),
            TargetedPopupCheck::Clear
        ));

        // Same-app popup above target -> Covered(popup), stops before target.
        let popup = make(20, 42, 101, "");
        let mut described = Vec::new();
        let res = same_app_surface_over_targeted_with(
            42,
            10,
            50.0,
            50.0,
            true,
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
            50.0,
            50.0,
            true,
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
                    91 => Some(make(91, 99, 101, "")),
                    92 => Some(make(92, 42, 0, "Titled Sibling")),
                    _ => None,
                }
            },
        );
        assert!(matches!(res, TargetedPopupCheck::Clear));
        assert_eq!(described, vec![91, 92]);

        // Headless, non-finite coords, zero target, None hit, duplicate id,
        // None describe, and depth overflow all return FallbackRequired.
        assert!(matches!(
            same_app_surface_over_targeted_with(
                42,
                10,
                50.0,
                50.0,
                false,
                |_| panic!("headless must not call hit_below"),
                |_| None,
                |_| false,
                |_| None,
            ),
            TargetedPopupCheck::FallbackRequired
        ));
        assert!(matches!(
            same_app_surface_over_targeted_with(
                42,
                0,
                50.0,
                50.0,
                true,
                |_| Some((0, 0)),
                |_| None,
                |_| false,
                |_| None
            ),
            TargetedPopupCheck::FallbackRequired
        ));
        assert!(matches!(
            same_app_surface_over_targeted_with(
                42,
                10,
                f64::NAN,
                50.0,
                true,
                |_| Some((10, 0)),
                |_| None,
                |_| false,
                |_| None
            ),
            TargetedPopupCheck::FallbackRequired
        ));
        assert!(matches!(
            same_app_surface_over_targeted_with(
                42,
                10,
                50.0,
                50.0,
                true,
                |_| None,
                |_| None,
                |_| false,
                |_| None
            ),
            TargetedPopupCheck::FallbackRequired
        ));
        assert!(matches!(
            same_app_surface_over_targeted_with(
                42,
                10,
                50.0,
                50.0,
                true,
                |below| match below {
                    0 => Some((50, 0)),
                    50 => Some((50, 0)),
                    _ => None,
                },
                |_| None,
                |_| false,
                |_| Some(make(50, 99, 0, "Foreign")),
            ),
            TargetedPopupCheck::FallbackRequired
        ));
        assert!(matches!(
            same_app_surface_over_targeted_with(
                42,
                10,
                50.0,
                50.0,
                true,
                |below| (below == 0).then_some((50, 0)),
                |_| None,
                |_| false,
                |_| None,
            ),
            TargetedPopupCheck::FallbackRequired
        ));
        assert!(matches!(
            same_app_surface_over_targeted_with(
                42,
                999,
                50.0,
                50.0,
                true,
                |below| Some((below + 1, 0)),
                |_| None,
                |_| false,
                |id| Some(make(id, 99, 0, "Foreign")),
            ),
            TargetedPopupCheck::FallbackRequired
        ));
    }

    /// Confirm a popup or the target using mouse hits in the snapshot's z-order.
    fn mouse_hit_in(
        windows: &[WindowDescription],
        pid: i32,
        target: u32,
        x: f64,
        y: f64,
        hit_below: impl FnMut(u32) -> Option<u32>,
    ) -> Option<&WindowDescription> {
        mouse_hit_matching(
            windows,
            target,
            |window| popup_candidate_at(window, pid, x, y),
            hit_below,
        )
    }

    #[test]
    fn same_app_surface_over_targeted_filters_foreign_out_owner_and_fails_closed() {
        let make = |id, pid, layer, title: &str| WindowDescription {
            window_id: id,
            pid,
            app_name: "App".into(),
            title: title.into(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            layer,
            is_on_screen: true,
            alpha: 1.0,
        };

        let mut described = Vec::new();
        let mut resolved = Vec::new();
        let res = same_app_surface_over_targeted_with(
            42,
            10,
            50.0,
            50.0,
            true,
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
                    92 => Some(make(92, 42, 0, "Titled Sibling")),
                    93 => Some(make(93, 99, 101, "")),
                    94 => Some(make(94, 99, 101, "")),
                    95 => Some(make(95, 99, 101, "")),
                    _ => None,
                }
            },
        );
        assert!(matches!(res, TargetedPopupCheck::Clear));
        assert_eq!(resolved, vec![500, 501, 502, 503]);
        assert_eq!(described, vec![92, 93, 94, 95]);

        assert!(matches!(
            same_app_surface_over_targeted_with(
                42,
                10,
                50.0,
                50.0,
                true,
                |_| Some((50, 500)),
                |_| Some(99),
                |_| false,
                |_| panic!("must not describe duplicate foreign window"),
            ),
            TargetedPopupCheck::FallbackRequired
        ));
        assert!(matches!(
            same_app_surface_over_targeted_with(
                42,
                999,
                50.0,
                50.0,
                true,
                |below| Some((below + 1, 500)),
                |_| Some(99),
                |_| false,
                |_| panic!("must not describe foreign windows before depth cap"),
            ),
            TargetedPopupCheck::FallbackRequired
        ));

        assert_eq!(CONNECTION_PID_CACHE_TTL, Duration::from_secs(2));
        let cache = Mutex::new(ConnectionPidCache::default());
        let all_gen = std::cell::Cell::new(1u64);
        let t0 = Instant::now();
        let clock = std::cell::Cell::new(t0);
        assert_eq!(
            connection_pid_cached_with(
                0,
                &cache,
                2,
                CONNECTION_PID_CACHE_TTL,
                || all_gen.get(),
                || clock.get(),
                |_| panic!("cid == 0 must not call lookup")
            ),
            None
        );
        assert_eq!(
            connection_pid_cached_with(
                500,
                &cache,
                2,
                CONNECTION_PID_CACHE_TTL,
                || all_gen.get(),
                || clock.get(),
                |_| None
            ),
            None
        );
        assert_eq!(
            connection_pid_cached_with(
                500,
                &cache,
                2,
                CONNECTION_PID_CACHE_TTL,
                || all_gen.get(),
                || clock.get(),
                |_| Some(0)
            ),
            None
        );
        assert_eq!(
            connection_pid_cached_with(
                500,
                &cache,
                2,
                CONNECTION_PID_CACHE_TTL,
                || all_gen.get(),
                || clock.get(),
                |_| {
                    clock.set(t0 + Duration::from_millis(1500));
                    Some(99)
                }
            ),
            Some(99)
        );
        clock.set(t0 + CONNECTION_PID_CACHE_TTL - Duration::from_millis(1));
        assert_eq!(
            connection_pid_cached_with(
                500,
                &cache,
                2,
                CONNECTION_PID_CACHE_TTL,
                || all_gen.get(),
                || {
                    assert!(cache.try_lock().is_ok());
                    clock.get()
                },
                |_| panic!("cached cid must not re-query before TTL")
            ),
            Some(99)
        );
        clock.set(t0 + CONNECTION_PID_CACHE_TTL);
        let mut expired_requeried = false;
        assert_eq!(
            connection_pid_cached_with(
                500,
                &cache,
                2,
                CONNECTION_PID_CACHE_TTL,
                || all_gen.get(),
                || clock.get(),
                |_| {
                    expired_requeried = true;
                    Some(199)
                }
            ),
            Some(199)
        );
        assert!(expired_requeried);
        clock.set(t0);
        let mut skew_requeried = false;
        assert_eq!(
            connection_pid_cached_with(
                500,
                &cache,
                2,
                CONNECTION_PID_CACHE_TTL,
                || all_gen.get(),
                || clock.get(),
                |_| {
                    skew_requeried = true;
                    Some(299)
                }
            ),
            Some(299)
        );
        assert!(skew_requeried);
        clock.set(t0 + CONNECTION_PID_CACHE_TTL);
        assert_eq!(
            connection_pid_cached_with(
                500,
                &cache,
                2,
                CONNECTION_PID_CACHE_TTL,
                || all_gen.get(),
                || clock.get(),
                |_| panic!("newer entry must not be overwritten by older lookup")
            ),
            Some(199)
        );

        assert_eq!(
            connection_pid_cached_with(
                501,
                &cache,
                2,
                CONNECTION_PID_CACHE_TTL,
                || all_gen.get(),
                || clock.get(),
                |_| Some(100)
            ),
            Some(100)
        );
        assert_eq!(
            connection_pid_cached_with(
                502,
                &cache,
                2,
                CONNECTION_PID_CACHE_TTL,
                || all_gen.get(),
                || clock.get(),
                |_| Some(101)
            ),
            Some(101)
        );
        assert!(cache.lock().unwrap().entries.len() <= 2);

        assert_eq!(
            connection_pid_cached_with(
                503,
                &cache,
                2,
                CONNECTION_PID_CACHE_TTL,
                || all_gen.get(),
                || clock.get(),
                |_| {
                    all_gen.set(2);
                    Some(102)
                }
            ),
            None
        );
        let mut called = false;
        assert_eq!(
            connection_pid_cached_with(
                503,
                &cache,
                2,
                CONNECTION_PID_CACHE_TTL,
                || all_gen.get(),
                || clock.get(),
                |_| {
                    called = true;
                    Some(103)
                }
            ),
            Some(103)
        );
        assert!(called);

        all_gen.set(3);
        let mut called_after = false;
        assert_eq!(
            connection_pid_cached_with(
                503,
                &cache,
                2,
                CONNECTION_PID_CACHE_TTL,
                || all_gen.get(),
                || clock.get(),
                |_| {
                    called_after = true;
                    Some(104)
                }
            ),
            Some(104)
        );
        assert!(called_after);
    }

    #[test]
    fn same_app_surface_over_in_skips_graphic_access_when_no_popup_candidate() {
        let target = chrome_main();
        let foreign = surface(11, 99, "", MENU_WINDOW_LAYER, 100., 50.);
        let titled = surface(12, 42, "Sibling", 0, 100., 50.);
        let popup = surface(13, 42, "", MENU_WINDOW_LAYER, 100., 50.);
        let clear_windows = [foreign, titled, target.clone()];

        assert_eq!(
            same_app_surface_over_in_with(
                &clear_windows,
                42,
                10,
                150.,
                80.,
                || panic!("has_graphic_access must not run when surface_over_in is None"),
                || panic!("AppKit must not run when surface_over_in is None"),
                |_| panic!("SkyLight must not run when surface_over_in is None"),
            ),
            None
        );

        let with_popup = [popup.clone(), target.clone()];
        assert_eq!(
            same_app_surface_over_in_with(
                &with_popup,
                42,
                10,
                150.,
                400.,
                || panic!("has_graphic_access must not run when point misses popup"),
                || panic!("AppKit must not run when point misses popup"),
                |_| panic!("SkyLight must not run when point misses popup"),
            ),
            None
        );

        let mut checked = 0;
        assert_eq!(
            same_app_surface_over_in_with(
                &with_popup,
                42,
                10,
                150.,
                80.,
                || {
                    checked += 1;
                    false
                },
                || panic!("AppKit must not run without graphic access"),
                |_| panic!("SkyLight must not run without graphic access"),
            ),
            Some(popup.clone())
        );
        assert_eq!(checked, 1);

        assert_eq!(
            same_app_surface_over_in_with(
                &with_popup,
                42,
                10,
                150.,
                80.,
                || {
                    checked += 1;
                    true
                },
                || Some(Some(target)),
                |_| panic!("SkyLight must not run after AppKit returned a result"),
            ),
            None
        );
        assert_eq!(checked, 2);
    }
}

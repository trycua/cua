// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which display a window is on, and what that makes of its pixels.

use super::pixels::MAX_DIM;
use crate::{
    event_cache::{jittered_observer_ttl, Bounded, KeyedSingleFlight},
    windows::{WindowBounds, WindowDescription},
};
use core_graphics::display::{CGDirectDisplayID, CGDisplay, CGMainDisplayID};
use cua_driver_core::os::{Monitor, Refusal};
use std::{
    cmp::Reverse,
    sync::{Mutex, MutexGuard, OnceLock},
    time::{Duration, Instant},
};

/// Safety TTL for cached active-display geometry when a process does not spin
/// a `CFRunLoop` or cannot register `CGDisplayRegisterReconfigurationCallback`.
const ACTIVE_DISPLAY_CACHE_TTL: Duration = Duration::from_secs(5);
/// Observer-backed TTL when `CGDisplayRegisterReconfigurationCallback` is
/// registered and the main run loop is available (matching the Space and
/// window-parent caches).
const ACTIVE_DISPLAY_CACHE_OBSERVER_TTL: Duration = Duration::from_secs(300);

struct ActiveDisplaySnapshot {
    fetched_at: Instant,
    displays: Vec<Display>,
}

struct ActiveDisplayCache {
    /// Incremented on every invalidation so a concurrent fetch that started
    /// before a display reconfiguration cannot write a stale snapshot back.
    generation: u64,
    entry: Option<ActiveDisplaySnapshot>,
}

impl ActiveDisplayCache {
    const fn new() -> Self {
        Self {
            generation: 0,
            entry: None,
        }
    }

    fn invalidate(&mut self) -> Option<ActiveDisplaySnapshot> {
        self.generation = self.generation.wrapping_add(1);
        self.entry.take()
    }
}

fn active_display_cache() -> &'static Mutex<ActiveDisplayCache> {
    static CACHE: Mutex<ActiveDisplayCache> = Mutex::new(ActiveDisplayCache::new());
    &CACHE
}

fn lock_active_display_cache(
    cache: &Mutex<ActiveDisplayCache>,
) -> MutexGuard<'_, ActiveDisplayCache> {
    cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn active_display_cache_ttl(callback_registered: bool, main_queue_available: bool) -> Duration {
    if callback_registered && main_queue_available {
        jittered_observer_ttl(ACTIVE_DISPLAY_CACHE_OBSERVER_TTL)
    } else {
        ACTIVE_DISPLAY_CACHE_TTL
    }
}

/// Drop the cached active-display snapshot and advance its generation.
///
/// Safe to invoke from CoreGraphics's display-reconfiguration callback:
/// acquires only a leaf mutex, makes no CoreGraphics calls, and drops any
/// evicted snapshot outside the lock.
pub(crate) fn invalidate_active_display_cache() {
    let evicted = lock_active_display_cache(active_display_cache()).invalidate();
    drop(evicted);
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Display {
    pub id: u32,
    pub main: bool,
    pub frame: WindowBounds,
    /// Pixels per point, if the display reports a usable mode.
    pub scale: Option<f64>,
    pub mirrored: bool,
}

pub(crate) fn main_id() -> CGDirectDisplayID {
    // SAFETY: takes nothing and only reads WindowServer state.
    unsafe { CGMainDisplayID() }
}

pub(super) fn bounds(id: u32) -> WindowBounds {
    let bounds = CGDisplay::new(id).bounds();
    WindowBounds {
        x: bounds.origin.x,
        y: bounds.origin.y,
        width: bounds.size.width,
        height: bounds.size.height,
    }
}

type ActiveDisplayFlights = KeyedSingleFlight<(), u64, Option<Vec<Display>>>;

fn active_display_flights() -> &'static ActiveDisplayFlights {
    static FLIGHTS: OnceLock<ActiveDisplayFlights> = OnceLock::new();
    FLIGHTS.get_or_init(KeyedSingleFlight::new)
}

fn lookup_active(cache: &ActiveDisplayCache, ttl: Duration, now: Instant) -> Option<Vec<Display>> {
    let entry = cache.entry.as_ref()?;
    let age = now.checked_duration_since(entry.fetched_at)?;
    (age < ttl).then(|| entry.displays.clone())
}

fn active_with_flight<N, F>(
    cache: &Mutex<ActiveDisplayCache>,
    flights: &ActiveDisplayFlights,
    ttl: Duration,
    deadline: Option<Instant>,
    now: N,
    fetch: F,
) -> Bounded<Option<Vec<Display>>>
where
    N: Fn() -> Instant,
    F: FnOnce() -> Option<Vec<Display>>,
{
    let hit = {
        let guard = lock_active_display_cache(cache);
        lookup_active(&guard, ttl, now())
    };
    if let Some(cached) = hit {
        return Bounded::Ready(Some(cached));
    }
    flights.run_until(
        (),
        deadline,
        || lock_active_display_cache(cache).generation,
        move || {
            let (generation, started_at) = {
                let guard = lock_active_display_cache(cache);
                let current = now();
                if let Some(cached) = lookup_active(&guard, ttl, current) {
                    return Some(cached);
                }
                (guard.generation, current)
            };
            let displays = fetch()?;
            let replaced = {
                let mut guard = lock_active_display_cache(cache);
                if guard.generation == generation {
                    guard.entry.replace(ActiveDisplaySnapshot {
                        fetched_at: started_at,
                        displays: displays.clone(),
                    })
                } else {
                    None
                }
            };
            drop(replaced);
            Some(displays)
        },
    )
}

#[cfg(test)]
fn active_display_snapshot_with<N, F>(
    cache: &Mutex<ActiveDisplayCache>,
    ttl: Duration,
    now: N,
    fetch: F,
) -> Option<Vec<Display>>
where
    N: Fn() -> Instant,
    F: FnOnce() -> Option<Vec<Display>>,
{
    let flights = ActiveDisplayFlights::new();
    match active_with_flight(cache, &flights, ttl, None, now, fetch) {
        Bounded::Ready(displays) => displays,
        Bounded::TimedOut => unreachable!("unbounded active-display lookup cannot time out"),
    }
}

fn fetch_active_displays() -> Option<Vec<Display>> {
    let ids = CGDisplay::active_displays().ok()?;
    let main = main_id();
    let read = ids.into_iter().map(|id| {
        let display = CGDisplay::new(id);
        let mode = display.display_mode();
        let scale = mode.and_then(|mode| backing_scale(mode.width(), mode.pixel_width()));
        Display {
            id,
            main: id == main,
            frame: bounds(id),
            scale,
            mirrored: display.mirrors_display() != 0,
        }
    });
    Some(read.collect())
}

pub(super) fn active_within(deadline: Option<Instant>) -> Bounded<Vec<Display>> {
    let callback_registered = crate::os::screen::watch_displays();
    let ttl = active_display_cache_ttl(
        callback_registered,
        crate::ax::main_thread::main_queue_available(),
    );
    match active_with_flight(
        active_display_cache(),
        active_display_flights(),
        ttl,
        deadline,
        Instant::now,
        fetch_active_displays,
    ) {
        Bounded::Ready(displays) => Bounded::Ready(displays.unwrap_or_default()),
        Bounded::TimedOut => Bounded::TimedOut,
    }
}

pub(super) fn active() -> Vec<Display> {
    match active_within(None) {
        Bounded::Ready(displays) => displays,
        Bounded::TimedOut => Vec::new(),
    }
}

fn backing_scale(points: u64, pixels: u64) -> Option<f64> {
    (points > 0 && pixels > 0).then(|| pixels as f64 / points as f64)
}

impl Display {
    // A mode's dimensions are integral. Keep the desktop's published
    // half-step rounding while window capture can still use the exact ratio.
    pub(crate) fn backing_scale(&self) -> f64 {
        (self.scale.unwrap_or(1.) * 2.).round().max(1.) / 2.
    }

    fn name(&self) -> String {
        format!("display-{}", self.id)
    }

    pub(crate) fn monitor(&self) -> Monitor {
        let display = CGDisplay::new(self.id);
        self.report(display.is_active() && !display.is_asleep())
    }

    fn report(&self, awake: bool) -> Monitor {
        Monitor {
            name: self.name(),
            primary: self.main,
            powered: awake,
            size: Some((self.frame.width as u32, self.frame.height as u32)),
            scale: self.backing_scale(),
            frame_origin: awake.then_some((self.frame.x as i32, self.frame.y as i32)),
        }
    }
}

/// The cursor overlay, desktop report and capture all see the same list.
pub(crate) fn desktop() -> Vec<Display> {
    let mut displays = active();
    displays.retain(|d| !d.mirrored && edges(&d.frame).is_some());
    displays.sort_by_key(|d| !d.main);
    displays
}

/// A sleeping display may be online but missing from the active list until
/// wake_for_capture. Do not wake the Mac for an unknown id.
pub(crate) fn capture_id(selector: Option<&str>) -> Result<CGDirectDisplayID, Refusal> {
    let Some(name) = selector.filter(|s| *s != "primary") else {
        return Ok(main_id());
    };
    name.strip_prefix("display-")
        .and_then(|id| id.parse::<CGDirectDisplayID>().ok())
        .filter(|id| *id != 0 && format!("display-{id}") == name)
        .filter(|&id| {
            let display = CGDisplay::new(id);
            display.is_online() && display.mirrors_display() == 0
        })
        .ok_or_else(|| Refusal::display_unavailable(name))
}

/// Left, top, right and bottom of a rectangle that has a finite area.
fn edges(rect: &WindowBounds) -> Option<[f64; 4]> {
    let edges = [rect.x, rect.y, rect.x + rect.width, rect.y + rect.height];
    let [left, top, right, bottom] = edges;
    // A far enough origin swallows the size.
    let area = edges.iter().all(|edge| edge.is_finite()) && left < right && top < bottom;
    area.then_some(edges)
}

fn touches(a: &WindowBounds, b: &WindowBounds) -> bool {
    let (Some(a), Some(b)) = (edges(a), edges(b)) else {
        return false;
    };
    a[0] < b[2] && a[2] > b[0] && a[1] < b[3] && a[3] > b[1]
}

/// `frame` in the coordinates of a display that holds all of it.
fn local(frame: &WindowBounds, display: &WindowBounds) -> Option<WindowBounds> {
    let ([left, top, right, bottom], within) = (edges(frame)?, edges(display)?);
    let held = left >= within[0] && top >= within[1] && right <= within[2] && bottom <= within[3];
    let local = WindowBounds {
        x: left - within[0],
        y: top - within[1],
        ..frame.clone()
    };
    // Rounding far from the origin can hide a point that sticks out.
    let [_, _, right, bottom] = edges(&local)?;
    (held && right <= display.width && bottom <= display.height).then_some(local)
}

/// The one display that holds all of a window, and where the window is on it.
/// Mirrored and stacked displays overlap: the main one is preferred, then one
/// that mirrors nothing, then the sharpest.
pub(super) fn holding<'a>(
    window: &WindowDescription,
    displays: &'a [Display],
) -> Option<(&'a Display, WindowBounds)> {
    let held = displays
        .iter()
        .filter_map(|display| Some((display, local(&window.bounds, &display.frame)?)));
    let rank = |display: &Display| {
        let scale = display.scale.unwrap_or(1.0);
        let sharpest = Reverse((scale * 1000.0) as u64);
        (!display.main, display.mirrored, sharpest, display.id)
    };
    held.filter(|_| window.is_on_screen)
        .min_by_key(|(display, _)| rank(display))
}

/// Pixels per point of the display a window is on: of the sharpest where it
/// is on several, and of the main one where it is on none.
pub(super) fn scale_of(window: &WindowDescription, displays: &[Display]) -> Option<f64> {
    if let Some((display, _)) = holding(window, displays) {
        return Some(display.scale.unwrap_or(1.0));
    }
    let sharpest = |mirrored: bool| {
        let on = displays.iter().filter(|display| {
            (mirrored || !display.mirrored) && touches(&window.bounds, &display.frame)
        });
        on.map(|display| display.scale.unwrap_or(1.0))
            .reduce(f64::max)
    };
    let main = || displays.iter().find(|display| display.main)?.scale;
    sharpest(false).or_else(|| sharpest(true)).or_else(main)
}

/// Whole pixels of a side that is `points` long.
pub(super) fn pixels(points: f64, scale: f64) -> anyhow::Result<u32> {
    let pixels = (points * scale).round();
    if !(1.0..=f64::from(MAX_DIM)).contains(&pixels) {
        anyhow::bail!("a side of {points} pt at {scale}x is out of range 1..={MAX_DIM} px");
    }
    Ok(pixels as u32)
}

/// The size in pixels, and the scale, that a capture of `window` will have,
/// where its geometry leaves no doubt: an ordinary visible window, wholly on
/// the only display it touches. Alerts and panels are left to a capture.
pub(super) fn certain_size(
    window: &WindowDescription,
    displays: &[Display],
) -> Option<((u32, u32), f64)> {
    let (display, _) = holding(window, displays)?;
    let touched = displays
        .iter()
        .filter(|display| touches(&window.bounds, &display.frame));
    let scale = display.scale.filter(|scale| [1.0, 2.0].contains(scale))?;
    if window.layer != 0 || window.alpha <= 0.0 || touched.count() != 1 {
        return None;
    }
    let size = (
        pixels(window.bounds.width, scale).ok()?,
        pixels(window.bounds.height, scale).ok()?,
    );
    Some((size, scale))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> WindowBounds {
        WindowBounds {
            x,
            y,
            width,
            height,
        }
    }

    fn window(bounds: WindowBounds) -> WindowDescription {
        WindowDescription {
            window_id: 7,
            pid: 42,
            app_name: String::new(),
            title: String::new(),
            bounds,
            layer: 0,
            is_on_screen: true,
            alpha: 1.0,
        }
    }

    fn display(id: u32, frame: WindowBounds, scale: f64) -> Display {
        Display {
            id,
            main: id == 1,
            frame,
            scale: Some(scale),
            mirrored: false,
        }
    }

    /// A 2x main display with a 1x one on its left.
    fn two() -> [Display; 2] {
        [
            display(1, rect(0., 0., 1512., 982.), 2.0),
            display(2, rect(-2560., 0., 2560., 1440.), 1.0),
        ]
    }

    #[test]
    #[ignore = "requires a live Retina display"]
    fn main_display_scale_matches_current_mode() {
        let mode = CGDisplay::main().display_mode().unwrap();
        assert!(mode.pixel_width() > mode.width());
        let expected = (mode.pixel_width() as f64 / mode.width() as f64 * 2.).round() / 2.;
        let primary = desktop().into_iter().find(|d| d.main).unwrap();
        assert_eq!(primary.backing_scale(), expected);
        assert_eq!(capture_id(Some(&primary.name())).unwrap(), primary.id);
    }

    #[test]
    fn display_mode_widths_preserve_rounding_and_fallbacks() {
        let mut display = two()[0].clone();
        for (points, pixels, scale) in [
            (1920, 3840, 2.),
            (1920, 2879, 1.5),
            (0, 3840, 1.),
            (1920, 0, 1.),
        ] {
            display.scale = backing_scale(points, pixels);
            assert_eq!(display.backing_scale(), scale);
        }
    }

    #[test]
    fn desktop_reports_the_same_ids_points_and_scales_as_window_capture() {
        use cua_driver_core::os::{Display as Desktop, DisplayFrame};
        let [main, left] = two();
        let above = display(7, rect(-4333., -1440., 5120., 1440.), 1.5);
        let layout = Desktop::from_primary(
            "points",
            vec![left.report(true), main.report(true), above.report(true)],
        )
        .unwrap();
        assert_eq!(
            layout.monitors.as_ref().unwrap().outputs[0].name,
            "display-1"
        );
        for selector in [None, Some("primary"), Some("display-1")] {
            assert_eq!(
                layout.frame(selector).unwrap(),
                DisplayFrame {
                    origin: (0, 0),
                    screen: (1512, 982),
                    scale: 2.,
                }
            );
        }
        assert_eq!(
            layout.frame(Some("display-2")).unwrap(),
            DisplayFrame {
                origin: (-2560, 0),
                screen: (2560, 1440),
                scale: 1.,
            }
        );
        assert_eq!(
            layout.frame(Some("display-7")).unwrap(),
            DisplayFrame {
                origin: (-4333, -1440),
                screen: (5120, 1440),
                scale: 1.5,
            }
        );
        assert!(layout.frame(Some("display-3")).is_err());
        let asleep =
            Desktop::from_primary("points", vec![main.report(true), left.report(false)]).unwrap();
        assert!(asleep.frame(Some("display-2")).is_err());
        for id in ["display-0", "display-01", "display-", "1", "main"] {
            assert!(capture_id(Some(id)).is_err());
        }
    }

    #[test]
    fn a_size_is_certain_only_for_a_plain_window_on_one_display() {
        let size = |window: &WindowDescription| certain_size(window, &two());
        let on = |x, w, h| window(rect(x, 10.5, w, h));
        assert_eq!(size(&on(20., 900., 682.)), Some(((1800, 1364), 2.0)));
        assert_eq!(size(&on(-2000., 900., 682.)), Some(((900, 682), 1.0)));
        // Rounded once it is scaled, as a capture is.
        assert_eq!(size(&on(10.5, 100.25, 60.2)), Some(((201, 120), 2.0)));

        let plain = on(20., 300., 200.);
        let odd = [
            on(-150., 300., 200.),
            on(1400., 300., 200.),
            on(0., 0., 0.),
            on(20., f64::NAN, 200.),
            on(20., f64::INFINITY, 200.),
            WindowDescription {
                is_on_screen: false,
                ..plain.clone()
            },
            WindowDescription {
                layer: 8,
                ..plain.clone()
            },
            WindowDescription {
                alpha: 0.0,
                ..plain.clone()
            },
        ];
        assert!(size(&plain).is_some());
        for window in odd {
            assert_eq!(size(&window), None, "{window:?}");
        }
        for scale in [None, Some(1.5)] {
            let screen = Display {
                scale,
                ..two()[0].clone()
            };
            assert_eq!(certain_size(&plain, &[screen]), None);
        }
    }

    #[test]
    fn a_window_is_placed_on_the_display_that_holds_all_of_it() {
        let screen = rect(-1920., 100., 1920., 1080.);
        let held = local(&rect(-1900., 130., 300., 200.), &screen);
        assert_eq!(held, Some(rect(20., 30., 300., 200.)));
        assert_eq!(local(&screen, &screen), Some(rect(0., 0., 1920., 1080.)));
        for out in [
            rect(-1921., 100., 300., 200.),
            rect(-200., 100., 300., 200.),
            rect(-1900., 1000., 300., 200.),
            rect(-1900., 130., 0., 200.),
            rect(1e300, 130., 300., 200.),
        ] {
            assert_eq!(local(&out, &screen), None, "{out:?}");
        }
    }

    #[test]
    fn stacked_displays_prefer_the_main_then_the_original_then_the_sharpest() {
        let frame = rect(0., 0., 1000., 800.);
        let window = window(rect(10., 10., 100., 100.));
        let mirror = Display {
            mirrored: true,
            ..display(2, frame.clone(), 2.0)
        };
        let original = display(4, frame.clone(), 1.0);
        let sharp = display(5, frame.clone(), 2.0);
        let main = display(1, frame, 1.0);
        let chosen = |displays: &[Display]| holding(&window, displays).unwrap().0.id;
        assert_eq!(chosen(&[mirror.clone(), original.clone()]), 4);
        assert_eq!(chosen(&[original.clone(), sharp.clone()]), 5);
        assert_eq!(chosen(&[mirror, original, sharp, main]), 1);
    }

    #[test]
    fn a_window_across_displays_has_the_sharpest_scale_and_one_off_them_the_main() {
        let scale = |bounds| scale_of(&window(bounds), &two());
        assert_eq!(scale(rect(-100., 10., 300., 200.)), Some(2.0));
        assert_eq!(scale(rect(-900., 10., 300., 200.)), Some(1.0));
        assert_eq!(scale(rect(9000., 10., 300., 200.)), Some(2.0));
        assert_eq!(scale_of(&window(rect(0., 0., 9., 9.)), &[]), None);
    }

    #[test]
    fn active_display_cache_hits_expires_fences_and_handles_clock_and_errors() {
        use std::cell::Cell;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc, Arc,
        };

        assert_eq!(
            active_display_cache_ttl(false, false),
            ACTIVE_DISPLAY_CACHE_TTL
        );
        assert_eq!(
            active_display_cache_ttl(true, false),
            ACTIVE_DISPLAY_CACHE_TTL
        );
        assert_eq!(
            active_display_cache_ttl(false, true),
            ACTIVE_DISPLAY_CACHE_TTL
        );
        assert_eq!(
            active_display_cache_ttl(true, true),
            jittered_observer_ttl(ACTIVE_DISPLAY_CACHE_OBSERVER_TTL)
        );

        let cache = Mutex::new(ActiveDisplayCache::new());
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let ttl = ACTIVE_DISPLAY_CACHE_OBSERVER_TTL;
        let snapshot_a = two().to_vec();
        let snapshot_b = vec![display(3, rect(0., 0., 1920., 1080.), 1.0)];

        // Failed fetch is not cached.
        assert_eq!(
            active_display_snapshot_with(&cache, ttl, || clock.get(), || None),
            None
        );
        assert!(lock_active_display_cache(&cache).entry.is_none());

        // Slow fetch stamps `started_at` (before `fetch` ran) so it cannot extend TTL.
        let got = active_display_snapshot_with(
            &cache,
            ttl,
            || clock.get(),
            || {
                clock.set(t0 + Duration::from_secs(10));
                Some(snapshot_a.clone())
            },
        );
        assert_eq!(got, Some(snapshot_a.clone()));
        assert_eq!(
            lock_active_display_cache(&cache)
                .entry
                .as_ref()
                .map(|e| e.fetched_at),
            Some(t0)
        );

        // Warm hit before TTL returns cached snapshot with zero fetch calls.
        clock.set(t0 + ttl - Duration::from_secs(1));
        assert_eq!(
            active_display_snapshot_with(
                &cache,
                ttl,
                || clock.get(),
                || { panic!("warm active-display cache must not re-fetch") }
            ),
            Some(snapshot_a.clone())
        );

        // Clock regression (`now < fetched_at`) fails closed and re-fetches.
        clock.set(t0 - Duration::from_secs(1));
        assert_eq!(
            active_display_snapshot_with(&cache, ttl, || clock.get(), || Some(snapshot_b.clone())),
            Some(snapshot_b.clone())
        );

        // At TTL expiry (measured from `t0 - 1s`), triggers a fresh fetch.
        clock.set(t0 - Duration::from_secs(1) + ttl);
        assert_eq!(
            active_display_snapshot_with(&cache, ttl, || clock.get(), || Some(snapshot_a.clone())),
            Some(snapshot_a.clone())
        );

        // Concurrent invalidation during an in-flight fetch blocks stale writeback.
        let shared = Arc::new(Mutex::new(ActiveDisplayCache::new()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let fetches = Arc::new(AtomicUsize::new(0));
        let shared_bg = Arc::clone(&shared);
        let fetches_bg = Arc::clone(&fetches);
        let stale = snapshot_a.clone();
        let handle = std::thread::spawn(move || {
            active_display_snapshot_with(
                &shared_bg,
                ttl,
                move || t0,
                move || {
                    fetches_bg.fetch_add(1, Ordering::SeqCst);
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    Some(stale)
                },
            )
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let _ = lock_active_display_cache(&shared).invalidate();
        let _ = release_tx.send(());
        assert_eq!(handle.join().unwrap(), Some(snapshot_a));
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
        assert!(
            lock_active_display_cache(&shared).entry.is_none(),
            "stale fetch started before invalidation must not populate cache"
        );
    }

    #[test]
    fn displays_changed_callback_invalidates_global_active_display_cache() {
        let _serial = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let seeded = vec![display(99, rect(0., 0., 1440., 900.), 2.0)];
        {
            let mut guard = lock_active_display_cache(active_display_cache());
            guard.entry = Some(ActiveDisplaySnapshot {
                fetched_at: Instant::now(),
                displays: seeded.clone(),
            });
        }
        let gen_before = lock_active_display_cache(active_display_cache()).generation;

        crate::os::screen::report_display_change_for_test();

        let guard = lock_active_display_cache(active_display_cache());
        assert!(
            guard.generation.wrapping_sub(gen_before) >= 1,
            "displays_changed must advance active-display cache generation"
        );
        assert!(
            guard.entry.is_none(),
            "displays_changed must clear cached active-display snapshot"
        );
    }

    #[test]
    fn active_display_cache_ttl_expiry_and_reconfig_invalidation() {
        assert_eq!(
            active_display_cache_ttl(false, false),
            ACTIVE_DISPLAY_CACHE_TTL
        );
        assert_eq!(
            active_display_cache_ttl(true, false),
            ACTIVE_DISPLAY_CACHE_TTL
        );
        assert_eq!(
            active_display_cache_ttl(false, true),
            ACTIVE_DISPLAY_CACHE_TTL
        );
        assert_eq!(ACTIVE_DISPLAY_CACHE_OBSERVER_TTL, Duration::from_secs(300));
        let observer_ttl = active_display_cache_ttl(true, true);
        assert_eq!(
            observer_ttl,
            jittered_observer_ttl(ACTIVE_DISPLAY_CACHE_OBSERVER_TTL)
        );
        assert!(
            observer_ttl >= Duration::from_secs(255) && observer_ttl <= Duration::from_secs(345)
        );

        let cache = Mutex::new(ActiveDisplayCache::new());
        let flights = ActiveDisplayFlights::new();
        let t0 = Instant::now();
        let first = vec![display(1, rect(0., 0., 1000., 800.), 2.0)];
        let second = vec![display(2, rect(0., 0., 1920., 1080.), 1.0)];

        // Failed fetches (`None`) are not cached.
        assert_eq!(
            active_with_flight(&cache, &flights, observer_ttl, None, || t0, || None),
            Bounded::Ready(None)
        );
        assert!(cache.lock().unwrap().entry.is_none());

        assert_eq!(
            active_with_flight(
                &cache,
                &flights,
                observer_ttl,
                None,
                || t0,
                || Some(first.clone())
            ),
            Bounded::Ready(Some(first.clone()))
        );
        assert_eq!(
            active_with_flight(
                &cache,
                &flights,
                observer_ttl,
                None,
                || t0 + Duration::from_secs(200),
                || panic!("display snapshot must remain warm within jittered 300 s TTL")
            ),
            Bounded::Ready(Some(first))
        );
        assert_eq!(
            active_with_flight(
                &cache,
                &flights,
                observer_ttl,
                None,
                || t0 + observer_ttl,
                || Some(second.clone())
            ),
            Bounded::Ready(Some(second))
        );

        let _serial = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let before = crate::os::screen::display_changes();
        let gen_before = lock_active_display_cache(active_display_cache()).generation;
        crate::os::screen::report_display_change_for_test();
        assert!(crate::os::screen::display_changes() > before);
        let guard = lock_active_display_cache(active_display_cache());
        assert!(guard.generation > gen_before);
        assert!(guard.entry.is_none());
    }

    #[test]
    fn active_display_single_flight_coalesces_and_fences_invalidations() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc, Arc,
        };

        let cache = Arc::new(Mutex::new(ActiveDisplayCache::new()));
        let flights = Arc::new(ActiveDisplayFlights::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let ttl = Duration::from_secs(300);

        let d1 = vec![display(1, rect(0., 0., 1280., 720.), 2.0)];
        let d2 = vec![display(2, rect(0., 0., 2560., 1440.), 1.0)];

        let c1 = Arc::clone(&cache);
        let f1 = Arc::clone(&flights);
        let n1 = Arc::clone(&calls);
        let d1_clone = d1.clone();
        let t1 = std::thread::spawn(move || {
            active_with_flight(&c1, &f1, ttl, None, Instant::now, || {
                n1.fetch_add(1, Ordering::SeqCst);
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                Some(d1_clone)
            })
        });
        entered_rx.recv().expect("display leader entered");

        let c2 = Arc::clone(&cache);
        let f2 = Arc::clone(&flights);
        let n2 = Arc::clone(&calls);
        let t2 = std::thread::spawn(move || {
            active_with_flight(&c2, &f2, ttl, None, Instant::now, || {
                n2.fetch_add(1, Ordering::SeqCst);
                Some(Vec::new())
            })
        });
        let timed_out = active_with_flight(
            &cache,
            &flights,
            ttl,
            Some(Instant::now() + Duration::from_millis(20)),
            Instant::now,
            || panic!("coalesced display waiter must not fetch on timeout"),
        );
        assert_eq!(timed_out, Bounded::TimedOut);

        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while flights.flight_holders(&()) < 4 {
            assert!(
                Instant::now() < wait_deadline,
                "display follower did not join in-flight leader"
            );
            std::thread::yield_now();
        }
        cache.lock().unwrap().invalidate();
        let fresh = active_with_flight(&cache, &flights, ttl, None, Instant::now, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(d2.clone())
        });
        assert_eq!(fresh, Bounded::Ready(Some(d2.clone())));

        let _ = release_tx.send(());
        assert_eq!(t1.join().unwrap(), Bounded::Ready(Some(d1.clone())));
        assert_eq!(t2.join().unwrap(), Bounded::Ready(Some(d1)));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            active_with_flight(&cache, &flights, ttl, None, Instant::now, || {
                panic!("fresh post-invalidation display snapshot must remain cached")
            }),
            Bounded::Ready(Some(d2))
        );
    }
}

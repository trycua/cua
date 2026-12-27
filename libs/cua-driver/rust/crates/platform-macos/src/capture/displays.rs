// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which display a window is on, and what that makes of its pixels.

use super::pixels::MAX_DIM;
use crate::windows::{WindowBounds, WindowDescription};
use core_graphics::display::{CGDisplay, CGMainDisplayID};
use std::cmp::Reverse;

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Display {
    pub id: u32,
    pub main: bool,
    pub frame: WindowBounds,
    /// Pixels per point, if the display reports a usable mode.
    pub scale: Option<f64>,
    pub mirrored: bool,
}

pub(super) fn main_id() -> u32 {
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

pub(super) fn active() -> Vec<Display> {
    let main = main_id();
    let ids = CGDisplay::active_displays().unwrap_or_default();
    let read = ids.into_iter().map(|id| {
        let display = CGDisplay::new(id);
        let mode = display.display_mode();
        let scale = mode.map(|mode| mode.pixel_width() as f64 / mode.width() as f64);
        Display {
            id,
            main: id == main,
            frame: bounds(id),
            scale: scale.filter(|scale| scale.is_finite() && *scale > 0.0),
            mirrored: display.mirrors_display() != 0,
        }
    });
    read.collect()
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
}

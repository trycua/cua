// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::display_awake::DisplayAsleep;
use core_graphics::display::{
    CGDirectDisplayID, CGDisplay, CGDisplayBounds, CGDisplayRegisterReconfigurationCallback,
    CGMainDisplayID,
};
use cua_driver_core::os::{
    DesktopDetail, Display, DisplayInfo, Monitor, Monitors, Pointer, PointerSource, RawDesktop,
    Refusal, RefusalCode,
};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    OnceLock,
};

static CHANGES: AtomicU64 = AtomicU64::new(0);

/// How often the displays changed since [`watch_displays`].
pub(crate) fn display_changes() -> u64 {
    CHANGES.load(Ordering::Acquire)
}

unsafe extern "C" fn displays_changed(
    _display: CGDirectDisplayID,
    _flags: u32,
    _user_info: *const libc::c_void,
) {
    CHANGES.fetch_add(1, Ordering::AcqRel);
    crate::capture::invalidate_active_display_cache();
    crate::capture::invalidate_visible_frame_cache();
    crate::input::skylight::invalidate_space_cache();
    crate::windows::invalidate_window_description_cache();
    crate::events::note_displays();
}

fn watch_displays_with(
    registered: &OnceLock<bool>,
    has_graphic_access: impl FnOnce() -> bool,
    register: impl FnOnce() -> bool,
) -> bool {
    if let Some(&registered) = registered.get() {
        return registered;
    }
    if !has_graphic_access() {
        return false;
    }
    *registered.get_or_init(register)
}

/// Have CoreGraphics report display changes; `false` when it does not.
pub(crate) fn watch_displays() -> bool {
    static REGISTERED: OnceLock<bool> = OnceLock::new();
    watch_displays_with(&REGISTERED, crate::session::has_graphic_access, || {
        // SAFETY: the callback lives as long as the process, makes no
        // CoreGraphics call and never reads `user_info`.
        let status =
            unsafe { CGDisplayRegisterReconfigurationCallback(displays_changed, std::ptr::null()) };
        if status != 0 {
            tracing::debug!(status, "display changes will not be reported");
            false
        } else {
            crate::capture::invalidate_active_display_cache();
            crate::capture::invalidate_visible_frame_cache();
            true
        }
    })
}

/// Convert uncapped native pixels from `get_desktop_state` into logical points.
/// Session frames have already been mapped to points at dispatch.
pub(crate) fn desktop_screenshot_point(
    call: &cua_driver_core::command::Call,
    x: f64,
    y: f64,
) -> (f64, f64) {
    if call.pixels == cua_driver_core::command::Pixels::Native {
        return (x, y);
    }
    let scale = main_screen_size().map_or(1.0, |(_, _, scale)| scale);
    desktop_screenshot_point_for_scale(x, y, scale)
}

pub(crate) fn desktop_screenshot_point_for_scale(x: f64, y: f64, scale: f64) -> (f64, f64) {
    (x / scale, y / scale)
}

#[cfg(test)]
pub(crate) fn report_display_change_for_test() {
    // SAFETY: the callback ignores its arguments.
    unsafe { displays_changed(1, 0, std::ptr::null()) };
}

/// The main display in points, and its backing scale. CoreGraphics answers on
/// any thread; `NSScreen` only on the main one.
pub(crate) fn main_screen_size() -> Option<(i64, i64, f64)> {
    // SAFETY: both calls are thread-safe and take a plain id.
    let (id, bounds) = unsafe {
        let id = CGMainDisplayID();
        (id, CGDisplayBounds(id))
    };
    let (w, h) = (bounds.size.width as i64, bounds.size.height as i64);
    (id != 0 && w != 0 && h != 0).then(|| (w, h, backing_scale(id)))
}

/// Backing pixels per point of a display's current mode.
pub(crate) fn backing_scale(display_id: u32) -> f64 {
    CGDisplay::new(display_id)
        .display_mode()
        .map_or(1.0, |mode| {
            backing_scale_from_widths(mode.width(), mode.pixel_width())
        })
}

fn backing_scale_from_widths(points: u64, pixels: u64) -> f64 {
    if points == 0 || pixels == 0 {
        return 1.0;
    }
    // To the nearest half: a mode's widths are whole numbers.
    (pixels as f64 / points as f64 * 2.0).round() / 2.0
}

/// Every active display that shows its own part of the desktop, the main one
/// first, with its backing scale.
pub(crate) fn desktop_displays() -> Vec<(DisplayInfo, f64)> {
    let main = CGDisplay::main().id;
    let mut ids = CGDisplay::active_displays().unwrap_or_default();
    // A mirror shows its source.
    ids.retain(|id| CGDisplay::new(*id).mirrors_display() == 0);
    ids.sort_by_key(|id| *id != main);
    ids.into_iter()
        .map(crate::virtual_display::bounds_of)
        .filter(|bounds| bounds.width > 0.0 && bounds.height > 0.0)
        .map(|bounds| {
            let scale = backing_scale(bounds.display_id);
            (bounds, scale)
        })
        .collect()
}

/// The displays by their place on the desktop, where there is more than one.
///
/// The desktop frame is the main display, whose top-left corner is the origin
/// of window coordinates. So the corner of another display, which can be
/// negative, is outside that frame, as is all a desktop capture leaves out.
fn monitors(displays: &[(DisplayInfo, f64)]) -> Option<Monitors> {
    let output = |(display, scale): &(DisplayInfo, f64)| Monitor {
        // `NSScreen` has the product name, but only on the main thread.
        name: format!("display-{}", display.display_id),
        size: Some((display.width as u32, display.height as u32)),
        scale: *scale,
        // A display that sleeps is not active.
        powered: true,
        frame_origin: Some((display.x as i32, display.y as i32)),
    };
    (displays.len() > 1).then(|| Monitors {
        origin: (0, 0),
        outputs: displays.iter().map(output).collect(),
    })
}

pub(crate) fn display() -> Result<Display, Refusal> {
    let (width, height, scale) =
        main_screen_size().ok_or_else(|| Refusal::failed("no main display detected"))?;
    Ok(Display {
        width,
        height,
        unit: "points",
        scale,
        monitors: monitors(&desktop_displays()),
    })
}

pub(crate) fn pointer() -> Result<Option<Pointer>, Refusal> {
    let (x, y) = super::cursor::pointer_location()
        .ok_or_else(|| Refusal::failed("the pointer position could not be read"))?;
    Ok(Some(Pointer {
        x: x as i64,
        y: y as i64,
        source: PointerSource::Os,
    }))
}

pub(crate) fn capture_display(cap: u32) -> Result<RawDesktop, Refusal> {
    let (width, height, scale) =
        main_screen_size().ok_or_else(|| Refusal::failed("no main display detected"))?;
    let (capture, overlay) = crate::capture::display_without_overlay(cap).map_err(|error| {
        if error.is::<DisplayAsleep>() {
            Refusal::new(RefusalCode::DisplayAsleep, error.to_string())
        } else {
            Refusal::from(error)
        }
    })?;
    Ok(RawDesktop {
        capture,
        screen: (width as u32, height as u32),
        scale: Some(scale),
        overlay,
        detail: DesktopDetail::Display,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires an attached macOS display; run explicitly on a native Retina host"]
    fn main_display_scale_matches_current_mode() {
        let display = CGDisplay::main();
        let mode = display
            .display_mode()
            .expect("main display should expose its current mode");
        assert!(
            mode.pixel_width() > mode.width(),
            "native Retina validation requires more backing pixels than points"
        );
        let expected = (mode.pixel_width() as f64 / mode.width() as f64 * 2.0).round() / 2.0;
        assert_eq!(backing_scale(display.id), expected);
    }

    #[test]
    fn display_mode_widths_preserve_rounding_and_fallbacks() {
        assert_eq!(backing_scale_from_widths(1920, 3840), 2.0);
        assert_eq!(backing_scale_from_widths(1920, 2880), 1.5);
        assert_eq!(backing_scale_from_widths(0, 3840), 1.0);
        assert_eq!(backing_scale_from_widths(1920, 0), 1.0);
    }

    #[test]
    fn only_several_displays_are_reported_and_by_their_place_on_the_desktop() {
        let display = |display_id, x, y, width, height| DisplayInfo {
            display_id,
            x,
            y,
            width,
            height,
        };
        let main = (display(1, 0.0, 0.0, 1728.0, 1117.0), 2.0);
        assert_eq!(monitors(&[]), None);
        assert_eq!(monitors(std::slice::from_ref(&main)), None);

        // One above and to the left of the main display.
        let other = (display(7, -4333.0, -1440.0, 5120.0, 1440.0), 1.0);
        let monitor = |name: &str, size, scale, at| Monitor {
            name: name.into(),
            size: Some(size),
            scale,
            powered: true,
            frame_origin: Some(at),
        };
        assert_eq!(
            monitors(&[main, other]),
            Some(Monitors {
                origin: (0, 0),
                outputs: vec![
                    monitor("display-1", (1728, 1117), 2.0, (0, 0)),
                    monitor("display-7", (5120, 1440), 1.0, (-4333, -1440)),
                ],
            })
        );
    }

    #[test]
    fn watch_displays_fast_path_skips_graphic_access_once_registered() {
        use std::cell::Cell;

        let registered = OnceLock::new();
        let graphic_checks = Cell::new(0u32);
        assert!(!watch_displays_with(
            &registered,
            || {
                graphic_checks.set(graphic_checks.get() + 1);
                false
            },
            || panic!("must not register without graphic access"),
        ));
        assert_eq!(graphic_checks.get(), 1);
        assert!(watch_displays_with(
            &registered,
            || {
                graphic_checks.set(graphic_checks.get() + 1);
                true
            },
            || true,
        ));
        assert_eq!(graphic_checks.get(), 2);
        assert!(watch_displays_with(
            &registered,
            || panic!("must not query graphic access after callback is registered"),
            || panic!("must not re-register"),
        ));
    }
}

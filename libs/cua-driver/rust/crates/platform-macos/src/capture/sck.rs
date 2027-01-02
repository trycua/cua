// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Single frames through ScreenCaptureKit.
//!
//! ScreenCaptureKit captures only what it listed, and listing is the slowest
//! step of a capture. The last list is a live handle that stays usable: every
//! read of it is checked against what WindowServer says now, and one that no
//! longer agrees is replaced.
//!
//! Sources:
//! - <https://developer.apple.com/documentation/screencapturekit/scscreenshotmanager>
//! - <https://developer.apple.com/documentation/screencapturekit/sccontentfilter/init(desktopindependentwindow:)>

use super::{
    displays::{self, pixels},
    menu_bar,
    pixels::{is_transparent, of_sck},
    RgbaFrame,
};
use crate::windows::{describe_window, WindowBounds, WindowDescription};
use cua_driver_core::{image_utils::capped_dimensions, CaptureFilter};
use objc2::rc::autoreleasepool;
use screencapturekit::{
    cg::CGRect,
    prelude::{SCContentFilter, SCShareableContent, SCStreamConfiguration},
    screenshot_manager::SCScreenshotManager,
    shareable_content::{SCDisplay, SCWindow},
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

/// A list, released inside an autorelease pool on whichever thread lets go.
struct Listed {
    content: Option<SCShareableContent>,
    /// Whether it has the off-screen and the desktop windows too.
    all: bool,
}

impl Drop for Listed {
    fn drop(&mut self) {
        autoreleasepool(|_| drop(self.content.take()));
    }
}

/// The last list ScreenCaptureKit gave.
static LISTED: Mutex<Option<Arc<Listed>>> = Mutex::new(None);

fn held(all: bool) -> Option<Arc<Listed>> {
    let held = LISTED.lock().unwrap_or_else(|held| held.into_inner());
    held.clone().filter(|held| held.all || !all)
}

fn list(all: bool) -> anyhow::Result<Arc<Listed>> {
    let content = SCShareableContent::create()
        .with_exclude_desktop_windows(!all)
        .with_on_screen_windows_only(!all)
        .get()
        .map_err(|error| anyhow::anyhow!("SCShareableContent::get failed: {error}"))?;
    let content = Some(content);
    let listed = Arc::new(Listed { content, all });
    let mut held = LISTED.lock().unwrap_or_else(|held| held.into_inner());
    let old = held.replace(listed.clone());
    drop(held);
    drop(old);
    Ok(listed)
}

pub(super) const GIVEN_UP: &str = "ScreenCaptureKit: the capture was given up";

/// The `SCShareableContent` enumeration scopes tried on a cache miss.
/// When `all` is already `true`, avoids enumerating every window twice.
fn list_modes(all: bool) -> &'static [bool] {
    if all {
        &[true]
    } else {
        &[false, true]
    }
}

/// Run `read` on the list that is held, then on a new one, and then on a list
/// of every window. `read` answers `None` for what the list does not have.
fn on_list<T>(
    all: bool,
    gave_up: &AtomicBool,
    read: impl Fn(&SCShareableContent) -> anyhow::Result<Option<T>>,
) -> anyhow::Result<T> {
    crate::capture_owner::claim()?;
    let look = |listed: Arc<Listed>| listed.content.as_ref().map_or(Ok(None), &read);
    if let Some(Ok(Some(found))) = held(all).map(look) {
        return Ok(found);
    }
    for &include_all in list_modes(all) {
        anyhow::ensure!(!gave_up.load(Ordering::Acquire), GIVEN_UP);
        if let Some(found) = look(list(include_all)?)? {
            return Ok(found);
        }
    }
    anyhow::bail!("ScreenCaptureKit does not list it (closed, or not capturable)")
}

/// An image, and the size in pixels of what it shows: ScreenCaptureKit can
/// scale it down on the GPU.
pub(super) struct Shot {
    pub frame: RgbaFrame,
    pub native: (u32, u32),
}

/// An output of `size`. The hardware pointer stays out: ScreenCaptureKit
/// draws it by default, and with a desktop-independent window filter it grows
/// the captured area to take in a pointer that sits outside the window, then
/// shrinks that larger area into the configured size. The window then shows
/// up scaled and offset inside an image whose size still matches its bounds.
fn output((width, height): (u32, u32)) -> SCStreamConfiguration {
    SCStreamConfiguration::new()
        .with_width(width)
        .with_height(height)
        .with_shows_cursor(false)
}

/// Capture what `filter` shows, which is `native` pixels large. `source` cuts
/// a window out of its display.
///
/// Where the source is known exactly, ScreenCaptureKit scales it down to
/// `cap` and stretches it over the size the encoder would resize to, so a
/// pixel maps back as it does after that resize.
fn take(
    filter: &SCContentFilter,
    native: (u32, u32),
    source: Option<CGRect>,
    cap: Option<u32>,
) -> anyhow::Result<Shot> {
    let size = cap.map_or(native, |cap| capped_dimensions(native.0, native.1, cap));
    let mut config = output(size);
    if let Some(source) = source {
        config = config.with_source_rect(source);
    }
    if size != native {
        config = config.with_preserves_aspect_ratio(false);
    }
    let image = SCScreenshotManager::capture_image(filter, &config)
        .map_err(|error| anyhow::anyhow!("SCScreenshotManager::capture_image failed: {error}"))?;
    let frame = of_sck(&image)?;
    // A frame of another size was not scaled as planned: it is its own measure.
    let taken = (frame.width, frame.height);
    let native = if taken == size { native } else { taken };
    Ok(Shot { frame, native })
}

fn bounds(rect: CGRect) -> WindowBounds {
    WindowBounds {
        x: rect.origin.x,
        y: rect.origin.y,
        width: rect.size.width,
        height: rect.size.height,
    }
}

/// Whether two looks at a window saw one surface in one place. A changed one
/// is another image: moved, resized, hidden, or a reused window id.
pub(super) fn same(a: &WindowDescription, b: &WindowDescription) -> bool {
    let place = |w: &WindowDescription| (w.pid, w.layer, w.is_on_screen);
    place(a) == place(b) && a.bounds == b.bounds
}

/// `seen` in a list, if the list still shows it as it is.
fn find(
    content: &SCShareableContent,
    seen: &WindowDescription,
) -> anyhow::Result<Option<SCWindow>> {
    let mut windows = content.windows().into_iter();
    let Some(window) = windows.find(|window| window.window_id() == seen.window_id) else {
        return Ok(None);
    };
    let owner = window.owning_application().map(|app| app.process_id());
    let listed = WindowDescription {
        pid: owner.unwrap_or_default(),
        layer: window.window_layer(),
        is_on_screen: window.is_on_screen(),
        bounds: bounds(window.frame()),
        ..seen.clone()
    };
    anyhow::ensure!(
        same(&listed, seen),
        "ScreenCaptureKit lists window {} in another state than WindowServer",
        seen.window_id
    );
    Ok(Some(window))
}

/// The window alone, however it is placed.
///
/// A window taken from a list of the visible ones gives a filter that covers
/// only the part that is on a display, so this needs a list of them all.
fn whole(seen: &WindowDescription, gave_up: &AtomicBool) -> anyhow::Result<Shot> {
    on_list(true, gave_up, |content| {
        let Some(window) = find(content, seen)? else {
            return Ok(None);
        };
        let filter = SCContentFilter::create().with_window(&window).build();
        let (width, height) = content_size(&seen.bounds, &bounds(filter.content_rect()))?;
        let scale = f64::from(filter.point_pixel_scale());
        let native = (pixels(width, scale)?, pixels(height, scale)?);
        // Which area it scales is ScreenCaptureKit's to choose, so not here.
        take(&filter, native, None, None).map(Some)
    })
}

/// What a filter of one window captures is its content rectangle. One of
/// another size gives a crop, or a composite with another surface: the other
/// backends capture such a window whole.
fn content_size(window: &WindowBounds, content: &WindowBounds) -> anyhow::Result<(f64, f64)> {
    /// Fractional window geometry is rounded.
    const ROUNDING: f64 = 1.0;
    let usable = |side: f64| side.is_finite() && side > 0.0;
    if !usable(content.width) || !usable(content.height) {
        return Ok((window.width, window.height));
    }
    let near = |a: f64, b: f64| (a - b).abs() <= ROUNDING;
    anyhow::ensure!(
        near(content.width, window.width) && near(content.height, window.height),
        "ScreenCaptureKit would capture {:.2}x{:.2} pt of a window of {:.2}x{:.2} pt",
        content.width,
        content.height,
        window.width,
        window.height
    );
    Ok((content.width, content.height))
}

fn display_of(content: &SCShareableContent, id: u32) -> Option<SCDisplay> {
    let mut displays = content.displays().into_iter();
    // A list from before a rearrangement places it elsewhere.
    displays.find(|display| {
        display.display_id() == id && bounds(display.frame()) == displays::bounds(id)
    })
}

/// A visible window cut out of the display that holds all of it.
///
/// A filter of one window composites the parent of an attached sheet or a
/// modal child window and shrinks it into the child's bounds (#9254). A
/// display filter that includes only this window does not.
fn cut_out(
    seen: &WindowDescription,
    (display, local): (u32, &WindowBounds),
    cap: u32,
    gave_up: &AtomicBool,
) -> anyhow::Result<Shot> {
    on_list(false, gave_up, |content| {
        let Some((window, display)) = find(content, seen)?.zip(display_of(content, display)) else {
            return Ok(None);
        };
        let mut filter = SCContentFilter::create()
            .with_display(&display)
            .with_including_windows(&[&window])
            .build();
        filter.set_include_menu_bar(false);
        let scale = f64::from(filter.point_pixel_scale());
        let native = (pixels(local.width, scale)?, pixels(local.height, scale)?);
        let source = CGRect::new(local.x, local.y, local.width, local.height);
        take(&filter, native, Some(source), Some(cap)).map(Some)
    })
}

/// Capture a window as `seen`, or, if it changed meanwhile, as it is then.
/// The image is given out only with the look at the window that confirms it.
pub(super) fn window(
    mut seen: WindowDescription,
    cap: u32,
    gave_up: &AtomicBool,
) -> anyhow::Result<(Shot, WindowDescription)> {
    let id = seen.window_id;
    for _ in 0..2 {
        let displays = displays::active();
        let held = displays::holding(&seen, &displays).filter(|_| seen.layer >= 0);
        let mut shot = match held {
            Some((display, local)) => cut_out(&seen, (display.id, &local), cap, gave_up),
            None => whole(&seen, gave_up),
        };
        if held_blank(&shot) && !gave_up.load(Ordering::Acquire) {
            // The display filter shows nothing of some surfaces.
            shot = whole(&seen, gave_up);
        }
        let now = describe_window(id)
            .ok_or_else(|| anyhow::anyhow!("WindowServer no longer lists window {id}"))?;
        if same(&seen, &now) {
            return shot.map(|shot| (shot, now));
        }
        seen = now;
    }
    anyhow::bail!("window {id} changed twice while it was captured")
}

fn held_blank(shot: &anyhow::Result<Shot>) -> bool {
    shot.as_ref().is_ok_and(|shot| is_transparent(&shot.frame))
}

/// The list of applications is a snapshot. Reusing one could omit a newly
/// launched protected app. Keep the window allowlist and app denylist in the
/// same SCContentFilter, even when the selected display is virtual.
fn filtered_display(
    id: u32,
    leave_out: &[u32],
    cap: u32,
    policy: &CaptureFilter,
    gave_up: &AtomicBool,
) -> anyhow::Result<Shot> {
    use screencapturekit::shareable_content::SCRunningApplication;
    policy.validate()?;
    let listed = list(true)?;
    anyhow::ensure!(!gave_up.load(Ordering::Acquire), GIVEN_UP);
    let content = listed
        .content
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("no shareable content"))?;
    let display = display_of(content, id).ok_or_else(|| anyhow::anyhow!("display changed"))?;
    let excluded = |app: &SCRunningApplication| {
        let pid = u32::try_from(app.process_id()).ok();
        let bundle = app.bundle_identifier();
        let name = app.application_name();
        policy.excludes(pid, [bundle.as_str(), name.as_str()])
    };
    let builder = SCContentFilter::create().with_display(&display);
    let mut filter = if policy.include_window_ids.is_empty() {
        let apps = content.applications();
        let blocked: Vec<_> = apps
            .iter()
            .filter(|app| {
                // exceptingWindows would re-include the overlay. Exclude its
                // owner for this frame when the overlay is visible.
                excluded(app)
                    || (!leave_out.is_empty() && app.process_id() == std::process::id() as i32)
            })
            .collect();
        let protected = || -> anyhow::Result<()> {
            let windows = super::visibility::surfaces(policy)?;
            anyhow::ensure!(
                windows.iter().filter(|w| !policy.allows(w)).all(|w| blocked
                    .iter()
                    .any(|app| Some(app.process_id() as u32) == w.pid)),
                "WindowServer and ScreenCaptureKit disagree about protected applications"
            );
            Ok(())
        };
        protected()?;
        let hidden: Vec<_> = blocked
            .iter()
            .filter(|app| excluded(app))
            .map(|app| app.process_id())
            .collect();
        let mut native = builder.with_excluding_applications(&blocked, &[]).build();
        let shot = menu_bar::capture(
            || menu_bar::allowed(policy, id, &hidden),
            |show| {
                anyhow::ensure!(!gave_up.load(Ordering::Acquire), GIVEN_UP);
                native.set_include_menu_bar(show);
                take_display(&display, &native, cap)
            },
        )?;
        protected()?;
        return Ok(shot);
    } else {
        let windows = content.windows();
        let included: Vec<_> = windows
            .iter()
            .filter(|w| {
                policy.allows_window(w.window_id().into())
                    && !leave_out.contains(&w.window_id())
                    && w.owning_application().is_some_and(|app| !excluded(&app))
            })
            .collect();
        anyhow::ensure!(
            !included.is_empty(),
            "no allowed window on the requested display"
        );
        builder.with_including_windows(&included).build()
    };
    filter.set_include_menu_bar(false);
    take_display(&display, &filter, cap)
}

fn take_display(display: &SCDisplay, filter: &SCContentFilter, cap: u32) -> anyhow::Result<Shot> {
    let scale = f64::from(filter.point_pixel_scale());
    let frame = bounds(display.frame());
    let native = (pixels(frame.width, scale)?, pixels(frame.height, scale)?);
    take(filter, native, None, Some(cap))
}

/// Capture the selected display, excluding all of the overlay windows.
///
/// `SCScreenshotManager.captureImage(in:)` would need no list, but macOS
/// keeps the image of every call alive for the life of the process.
pub(super) fn display(
    id: core_graphics::display::CGDirectDisplayID,
    leave_out: &[u32],
    cap: u32,
    policy: Option<&CaptureFilter>,
    gave_up: &AtomicBool,
) -> anyhow::Result<Shot> {
    crate::capture_owner::claim()?;
    if let Some(policy) = policy {
        return filtered_display(id, leave_out, cap, policy, gave_up);
    }
    on_list(!leave_out.is_empty(), gave_up, |content| {
        let Some(display) = display_of(content, id) else {
            return Ok(None);
        };
        let mut overlays = Vec::new();
        if !leave_out.is_empty() {
            let windows = content.windows();
            for &id in leave_out {
                let Some(window) = windows.iter().find(|w| w.window_id() == id) else {
                    return Ok(None);
                };
                let owner = window.owning_application().map(|app| app.process_id());
                anyhow::ensure!(
                    owner == Some(std::process::id() as i32),
                    "overlay window {id} is not owned by this process"
                );
                overlays.push(window.clone());
            }
        }
        let mut filter = SCContentFilter::create()
            .with_display(&display)
            .with_excluding_windows(&overlays.iter().collect::<Vec<_>>())
            .build();
        // As `screencapture` does.
        filter.set_include_menu_bar(true);
        take_display(&display, &filter, cap).map(Some)
    })
}

/// Take one tiny frame, which makes macOS ask for its direct-capture consent.
/// Listing what could be captured does not.
pub(super) fn probe() -> bool {
    let tiny = |content: &SCShareableContent| {
        let Some(display) = content.displays().into_iter().next() else {
            return Ok(None);
        };
        let filter = SCContentFilter::create()
            .with_display(&display)
            .with_excluding_windows(&[])
            .build();
        SCScreenshotManager::capture_image(&filter, &output((16, 16)))?;
        Ok(Some(()))
    };
    // Populate the cached shareable-content handle with all windows so later
    // callers asking for either visible-only or full window lists can reuse it
    // without a second enumeration.
    on_list(true, &AtomicBool::new(false), tiny).is_ok()
}

/// The filter of a stream of one window.
pub(super) fn window_filter(seen: &WindowDescription) -> anyhow::Result<SCContentFilter> {
    on_list(true, &AtomicBool::new(false), |content| {
        let window = find(content, seen)?;
        Ok(window.map(|window| SCContentFilter::create().with_window(&window).build()))
    })
}

/// Whether the window is still what `seen` says.
pub(super) fn unchanged(seen: &WindowDescription) -> bool {
    describe_window(seen.window_id).is_some_and(|now| same(seen, &now))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sized(width: f64, height: f64) -> WindowBounds {
        WindowBounds {
            x: 0.0,
            y: 0.0,
            width,
            height,
        }
    }

    #[test]
    fn a_window_filter_that_covers_another_area_is_refused() {
        let window = sized(700., 892.);
        let size = |content| content_size(&window, &content).ok();
        assert_eq!(size(sized(700., 892.)), Some((700., 892.)));
        assert_eq!(size(sized(700.4, 891.2)), Some((700.4, 891.2)));
        assert_eq!(size(sized(0., 0.)), Some((700., 892.)));
        // Cut off at a display edge, and its parent instead of it.
        assert_eq!(size(sized(700., 737.)), None);
        assert_eq!(size(sized(1100., 900.)), None);
    }

    #[test]
    fn an_output_leaves_the_pointer_out() {
        let config = output((640, 480));
        assert_eq!((config.width(), config.height()), (640, 480));
        assert!(!config.shows_cursor());
    }

    #[test]
    fn list_modes_does_not_repeat_full_enumeration() {
        assert_eq!(list_modes(false), &[false, true]);
        assert_eq!(list_modes(true), &[true]);
    }
}

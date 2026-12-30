// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::{capture::displays, display_awake::DisplayAsleep};
use core_graphics::display::{CGDirectDisplayID, CGDisplayRegisterReconfigurationCallback};
use cua_driver_core::os::{
    DesktopDetail, Display, Pointer, PointerSource, RawDesktop, Refusal, RefusalCode,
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

#[cfg(test)]
pub(crate) fn report_display_change_for_test() {
    // SAFETY: the callback ignores its arguments.
    unsafe { displays_changed(1, 0, std::ptr::null()) };
}

pub(crate) fn display() -> Result<Display, Refusal> {
    let outputs = displays::desktop()
        .iter()
        .map(displays::Display::monitor)
        .collect();
    Display::from_primary("points", outputs)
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

pub(crate) fn capture_display(
    display_id: Option<&str>,
    cap: u32,
    filter: Option<&cua_driver_core::CaptureFilter>,
) -> Result<RawDesktop, Refusal> {
    let id = displays::capture_id(display_id)?;
    let (capture, overlay) =
        crate::capture::display_without_overlay(id, cap, filter).map_err(|error| {
            if error.is::<DisplayAsleep>() {
                Refusal::new(RefusalCode::DisplayAsleep, error.to_string())
            } else if filter.is_some() {
                cua_driver_core::CaptureFilter::unavailable(error.to_string())
            } else {
                Refusal::from(error)
            }
        })?;
    let frame = display()?.frame(display_id)?;
    Ok(RawDesktop {
        capture,
        display_id: display_id.unwrap_or("primary").into(),
        origin: frame.origin,
        screen: frame.screen,
        scale: Some(frame.scale),
        overlay,
        detail: DesktopDetail::Display,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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

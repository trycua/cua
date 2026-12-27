// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::os_backend::{
    DesktopDetail, Display, Pointer, PointerSource, RawCapture, RawDesktop, Refusal,
};
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN,
};

/// The primary display in physical pixels: the manifest makes the process
/// per-monitor DPI aware, so these are the pixels of a screenshot and a click.
fn physical_size() -> (i32, i32) {
    unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
}

fn scale() -> f64 {
    match unsafe { GetDpiForSystem() } {
        0 => 1.0,
        dpi => f64::from(dpi) / 96.0,
    }
}

pub(crate) fn display() -> Display {
    let (width, height) = physical_size();
    Display {
        width: width.into(),
        height: height.into(),
        unit: "pixels",
        scale: scale(),
        monitors: None,
    }
}

pub(crate) fn pointer() -> Result<Option<Pointer>, Refusal> {
    let mut at = POINT::default();
    unsafe { GetCursorPos(&mut at) }.map_err(|error| Refusal::failed(error.to_string()))?;
    Ok(Some(Pointer {
        x: at.x.into(),
        y: at.y.into(),
        source: PointerSource::Os,
    }))
}

pub(crate) fn capture_display() -> anyhow::Result<RawDesktop> {
    let (width, height) = physical_size();
    let (image, overlay) = crate::capture::screenshot_display_image_excluding_overlay()?;
    Ok(RawDesktop {
        capture: RawCapture {
            native: image.dimensions()?,
            image,
        },
        screen: (width as u32, height as u32),
        scale: Some(scale()),
        overlay,
        detail: DesktopDetail::Display,
    })
}

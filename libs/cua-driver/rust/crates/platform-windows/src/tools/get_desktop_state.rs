// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::image_utils::ScreenshotEncoding;
use cua_driver_core::os_backend::{Answer, DesktopImage, Display, Refusal};
use serde_json::json;

use super::impl_::physical_screen_size;

fn scale() -> f64 {
    let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForSystem() };
    if dpi == 0 {
        1.0
    } else {
        f64::from(dpi) / 96.0
    }
}
impl super::backend::Native {
    pub(super) fn capture_desktop(
        &self,
        _session: Option<&str>,
        cap: Option<u32>,
        encoding: ScreenshotEncoding,
    ) -> Result<DesktopImage, Refusal> {
        let failed = |error| Refusal::failed(format!("Desktop screenshot failed: {error}"));
        let (sw, sh) = physical_screen_size();
        let (raw, overlay) =
            crate::capture::screenshot_display_image_excluding_overlay().map_err(failed)?;
        let original = raw.dimensions().map_err(failed)?;
        let (bytes, w, h) = raw.encode(cap.unwrap_or(0), encoding).map_err(failed)?;
        Ok(DesktopImage {
            bytes,
            encoding,
            size: (w, h),
            original,
            screen: (sw as u32, sh as u32),
            scale: scale(),
            overlay,
            extra: json!({}),
            note: String::new(),
            windows: String::new(),
        })
    }
}

pub(super) fn display_metadata() -> Display {
    // With permonitorv2 DPI awareness (set in cua-driver.manifest),
    // SM_CXSCREEN/SM_CYSCREEN return PHYSICAL pixels — the same
    // coordinate space screenshots and pixel clicks use on Windows.
    // Report these as-is, along with the scale factor for reference.
    let (w, h) = physical_screen_size();
    Display {
        width: w.into(),
        height: h.into(),
        unit: "pixels",
        scale: scale(),
        monitors: None,
    }
}

pub(super) async fn pointer_metadata() -> Result<Answer, Refusal> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut pt = POINT { x: 0, y: 0 };
    if let Err(error) = unsafe { GetCursorPos(&mut pt) } {
        return Err(Refusal::failed(error.to_string()));
    }
    Ok(Answer::new(
        format!("✅ Cursor at ({}, {})", pt.x, pt.y),
        json!({ "x": pt.x, "y": pt.y }),
    ))
}

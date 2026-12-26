// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window screenshot via PrintWindow + GDI BitBlt on Windows, with a DXGI
//! Desktop Duplication fast path for fullscreen Direct3D windows.
//!
//! `PW_RENDERFULLCONTENT` (0x2) renders the window contents even if it is
//! occluded or off-screen for GDI-backed surfaces. The result is encoded as
//! base64 PNG in memory.
//!
//! ## Fullscreen Direct3D fast path
//!
//! A fullscreen, flip-model Direct3D swap chain — the presentation mode used
//! by Unity / Unreal games — is scanned out by the display controller instead
//! of being composed into the window's DWM redirection surface. DWM keeps only
//! the last composed copy, so PrintWindow (and a BitBlt from the window DC)
//! can return a stale frame while the display keeps updating. Windows that
//! fully cover a monitor are therefore captured from the real display image
//! through DXGI Desktop Duplication first ([`crate::dxgi_duplication`]); the
//! PrintWindow / WGC / BitBlt ladder below still covers every other window,
//! and every failure of the duplication path.
//!
//! ## UWP / DirectComposition fallback (CUA-542)
//!
//! `PrintWindow` doesn't capture DirectComposition-backed surfaces —
//! modern UWP / WinUI3 apps (Calculator, Photos, Settings, Win 11
//! Notepad) render directly to the GPU compositor and have no GDI back
//! buffer for `PrintWindow` to copy from. Result is an all-black image.
//!
//! When the PrintWindow result comes back mostly-black (sentinel for
//! that case), try Windows.Graphics.Capture first. If WGC fails or returns
//! an entirely black frame, retry WGC with a software WARP device before
//! falling back to a **screen-region BitBlt**: read the
//! window's on-screen bounds via `GetWindowRect`, BitBlt the matching
//! pixels off the desktop DC. This is the same approach the Windows
//! Snipping Tool's "Window" mode uses. Trade-off: only works when the
//! window is actually on-screen and not occluded by another window.
//! For our daemon-driven agent flow that's the common case anyway —
//! the daemon lives in the user's interactive session and the target
//! is typically a visible window the agent just launched.
//!
//! WGC reads the target's own surface, including occluded windows. Some
//! virtual graphics drivers return a successful but entirely black WGC
//! frame; screen-region captures retain their geometry and occlusion warning.

use anyhow::{bail, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use cua_driver_core::image_utils::{CapturedImage, RgbaFrame};
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, HBITMAP, HDC,
    HGDIOBJ, RGBQUAD, ROP_CODE, SRCCOPY,
};
use windows::Win32::Graphics::Gdi::{GetWindowDC, ReleaseDC};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::UI::WindowsAndMessaging::{
    DrawIconEx, GetCursorInfo, GetIconInfo, GetSystemMetrics, GetWindowThreadProcessId, CURSORINFO,
    CURSOR_SHOWING, DI_NORMAL, ICONINFO, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};
const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2u32);

mod frame_geometry {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct FrameGeometry {
        pub left: i32,
        pub top: i32,
        pub width: i32,
        pub height: i32,
    }

    impl FrameGeometry {
        pub fn from_bounds((left, top, right, bottom): (i32, i32, i32, i32)) -> Option<Self> {
            let width = right.checked_sub(left)?;
            let height = bottom.checked_sub(top)?;
            (width > 0 && height > 0).then_some(Self {
                left,
                top,
                width,
                height,
            })
        }

        pub fn cropped(self, bounds: Option<(i32, i32, i32, i32)>) -> Self {
            let crop = bounds.and_then(|(left, top, right, bottom)| {
                Self::from_bounds((
                    left.checked_add(1)?,
                    top.checked_add(1)?,
                    right.checked_sub(1)?,
                    bottom.checked_sub(1)?,
                ))
            });
            crop.filter(|crop| {
                let x = i64::from(crop.left) - i64::from(self.left);
                let y = i64::from(crop.top) - i64::from(self.top);
                x >= 0
                    && y >= 0
                    && x + i64::from(crop.width) <= i64::from(self.width)
                    && y + i64::from(crop.height) <= i64::from(self.height)
            })
            .unwrap_or(self)
        }

        pub fn local_point(self, x: i32, y: i32) -> Option<(f64, f64)> {
            let x = i64::from(x) - i64::from(self.left);
            let y = i64::from(y) - i64::from(self.top);
            (x >= 0 && y >= 0 && x < i64::from(self.width) && y < i64::from(self.height))
                .then_some((x as f64, y as f64))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::FrameGeometry;

        #[test]
        fn dwm_crop_maps_screen_point_to_actual_frame() {
            let frame = FrameGeometry::from_bounds((-100, 20, 300, 320)).unwrap();
            let crop = frame.cropped(Some((-92, 20, 292, 312)));
            assert_eq!(
                crop,
                FrameGeometry {
                    left: -91,
                    top: 21,
                    width: 382,
                    height: 290
                }
            );
            assert_eq!(crop.local_point(-90, 22), Some((1.0, 1.0)));
            assert_eq!(crop.local_point(291, 22), None);
            assert_eq!(crop.local_point(-92, 22), None);
            assert_eq!(crop.local_point(-90, 311), None);
            assert_eq!(crop.local_point(-90, 20), None);
        }

        #[test]
        fn failed_or_outside_crop_keeps_window_rect_origin() {
            let frame = FrameGeometry::from_bounds((100, -200, 500, 100)).unwrap();
            for bounds in [
                None,
                Some((0, 0, 100, 100)),
                Some((100, -200, 600, 100)),
                Some((100, -200, 101, -199)),
            ] {
                assert_eq!(frame.cropped(bounds), frame);
            }
            assert_eq!(frame.local_point(100, -200), Some((0.0, 0.0)));
            assert_eq!(frame.local_point(499, 99), Some((399.0, 299.0)));
        }

        #[test]
        fn extreme_bounds_and_points_do_not_overflow() {
            assert_eq!(FrameGeometry::from_bounds((i32::MIN, 0, i32::MAX, 1)), None);
            assert_eq!(FrameGeometry::from_bounds((0, 0, 1, 0)), None);
            let frame = FrameGeometry::from_bounds((0, 0, 100, 100)).unwrap();
            assert_eq!(frame.cropped(Some((i32::MAX, 0, i32::MIN, 100))), frame);
            assert_eq!(frame.cropped(Some((i32::MIN, 0, i32::MAX, 100))), frame);
            assert_eq!(frame.local_point(i32::MIN, i32::MAX), None);
        }
    }
}

use crate::capture_scale::{checked_bgra_byte_len, scale_logical_dims};
use crate::capture_source::CaptureSource;
use crate::print_window_hint::{BlackPrintWindows, WindowIdentity};
use frame_geometry::FrameGeometry;

/// After GetDIBits we have BGRA bytes from PrintWindow. If essentially every
/// pixel is fully-transparent black or fully-opaque black, treat the capture
/// as "PrintWindow didn't render this surface" and let the caller fall back
/// to the screen-region BitBlt path.
///
/// We sample sparsely (every 64th pixel) so the heuristic is cheap even on
/// 4K windows. The threshold is intentionally aggressive — UWP apps return
/// all-zeros bitmaps, not just dark frames — so legitimate dark UI doesn't
/// trip the fallback.
fn is_mostly_black_bgra(bgra: &[u8]) -> bool {
    if bgra.len() < 16 {
        return true;
    }
    let pixel_count = bgra.len() / 4;
    if pixel_count == 0 {
        return true;
    }
    let stride = (pixel_count / 1024).max(1);
    let mut sampled = 0usize;
    let mut black = 0usize;
    for i in (0..pixel_count).step_by(stride) {
        let off = i * 4;
        // BGRA layout. We consider a pixel "black" when B+G+R == 0,
        // regardless of alpha — that's the all-zero pattern UWP /
        // DirectComposition leaves behind.
        if bgra[off] == 0 && bgra[off + 1] == 0 && bgra[off + 2] == 0 {
            black += 1;
        }
        sampled += 1;
    }
    // > 99.5% of sampled pixels are black → treat as failed render.
    sampled > 0 && (black * 200) >= (sampled * 199)
}

/// A successful WGC API call does not guarantee usable target pixels. Confirm
/// exact RGB-black rather than reusing the sampled PrintWindow heuristic: a
/// sparse bright mark in an otherwise black window is still a valid frame.
fn validate_wgc_frame(pixels: &[u8], width: u32, height: u32) -> Result<()> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|count| count.checked_mul(4));
    if width == 0 || height == 0 || expected != Some(pixels.len()) {
        bail!("WGC returned invalid BGRA dimensions or buffer length");
    }
    if pixels
        .chunks_exact(4)
        .all(|pixel| pixel[0] == 0 && pixel[1] == 0 && pixel[2] == 0)
    {
        bail!("WGC returned an entirely RGB-black frame");
    }
    Ok(())
}

type Bounds = (i32, i32, i32, i32);

unsafe fn window_geometry(hwnd: HWND) -> Result<(FrameGeometry, Option<Bounds>)> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
    let mut rect = RECT::default();
    GetWindowRect(hwnd, &mut rect)?;
    let geometry = FrameGeometry::from_bounds((rect.left, rect.top, rect.right, rect.bottom))
        .ok_or_else(|| anyhow::anyhow!("window has invalid bounds"))?;
    let mut dwm = RECT::default();
    let bounds = DwmGetWindowAttribute(
        hwnd,
        DWMWA_EXTENDED_FRAME_BOUNDS,
        &mut dwm as *mut _ as *mut _,
        std::mem::size_of::<RECT>() as u32,
    )
    .ok()
    .map(|_| (dwm.left, dwm.top, dwm.right, dwm.bottom));
    Ok((geometry, bounds))
}

/// Use the exact same crop validation for capture and pixel/element mapping.
pub(crate) fn window_capture_origin(hwnd: u64) -> Option<(i32, i32)> {
    let (geometry, dwm) = unsafe { window_geometry(HWND(hwnd as *mut _)) }.ok()?;
    let geometry = geometry.cropped(dwm);
    Some((geometry.left, geometry.top))
}

/// Normalize either documented whole-window or DWM-frame WGC dimensions to
/// the same inset frame used by GDI capture and bitmap_to_screen. Reject a
/// resize race or unknown surface rather than inventing a pixel origin.
fn normalize_wgc_frame(
    pixels: Vec<u8>,
    width: u32,
    height: u32,
    window: FrameGeometry,
    dwm: Option<Bounds>,
) -> Result<(Vec<u8>, u32, u32, FrameGeometry)> {
    validate_wgc_frame(&pixels, width, height)?;
    let matches =
        |frame: FrameGeometry| frame.width as u32 == width && frame.height as u32 == height;
    let source = if matches(window) {
        window
    } else {
        dwm.and_then(FrameGeometry::from_bounds)
            .filter(|frame| window.cropped(dwm) != window && matches(*frame))
            .ok_or_else(|| {
                anyhow::anyhow!("WGC frame dimensions do not match current window bounds")
            })?
    };
    let frame = source.cropped(dwm);
    if frame == source {
        return Ok((pixels, width, height, frame));
    }
    let x = (frame.left - source.left) as usize;
    let y = (frame.top - source.top) as usize;
    let stride = width as usize * 4;
    let crop_stride = frame.width as usize * 4;
    let mut cropped = vec![0; crop_stride * frame.height as usize];
    for row in 0..frame.height as usize {
        let start = (y + row) * stride + x * 4;
        cropped[row * crop_stride..(row + 1) * crop_stride]
            .copy_from_slice(&pixels[start..start + crop_stride]);
    }
    validate_wgc_frame(&cropped, frame.width as u32, frame.height as u32)?;
    Ok((cropped, frame.width as u32, frame.height as u32, frame))
}

fn screenshot_window_via_wgc_checked(hwnd: u64) -> Result<(Vec<u8>, u32, u32, FrameGeometry)> {
    let validate = |frame: (Vec<u8>, u32, u32)| {
        let (geometry, dwm) = unsafe { window_geometry(HWND(hwnd as *mut _)) }?;
        normalize_wgc_frame(frame.0, frame.1, frame.2, geometry, dwm)
    };
    let hardware = crate::wgc::screenshot_window_via_wgc(hwnd).and_then(validate);
    match hardware {
        Ok(frame) => Ok(frame),
        Err(error) => {
            tracing::warn!(target: "cua-driver", "screenshot: hardware WGC unusable for hwnd 0x{hwnd:x}: {error}; retrying with software WARP.");
            crate::wgc::screenshot_window_via_wgc_software(hwnd)
                .and_then(validate)
                .map_err(|software| {
                    anyhow::anyhow!("hardware WGC failed: {error}; software WGC failed: {software}")
                })
        }
    }
}

/// Sample `WindowFromPoint` at `target`'s four inset corners and center,
/// returning `(exposed_samples, covered_samples)` across points that lie on a
/// display monitor. Uses `DWMWA_EXTENDED_FRAME_BOUNDS` when available (falling
/// back to `GetWindowRect`) so maximized/snapped windows do not lose corner
/// samples to off-monitor frame overhang. Returns `None` if `target` is null or
/// bounds cannot be read; windows `<= 4 px` in either dimension return
/// `Some((0, 0))`.
pub(crate) unsafe fn sample_window_visibility(target: HWND) -> Option<(usize, usize)> {
    use windows::Win32::Foundation::{POINT, RECT};
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
    use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONULL};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetWindowRect, WindowFromPoint, GA_ROOT,
    };

    if target.0.is_null() {
        return None;
    }
    let mut rect = RECT::default();
    let have_dwm = DwmGetWindowAttribute(
        target,
        DWMWA_EXTENDED_FRAME_BOUNDS,
        &mut rect as *mut _ as *mut _,
        std::mem::size_of::<RECT>() as u32,
    )
    .is_ok()
        && rect.right > rect.left
        && rect.bottom > rect.top;
    if !have_dwm && GetWindowRect(target, &mut rect).is_err() {
        return None;
    }
    let w = rect.right - rect.left;
    let h = rect.bottom - rect.top;
    if w <= 4 || h <= 4 {
        return Some((0, 0));
    }
    // 5 sample points: 4 corners (inset 2 px) + center.
    let pts: [(i32, i32); 5] = [
        (rect.left + 2, rect.top + 2),
        (rect.right - 3, rect.top + 2),
        (rect.left + 2, rect.bottom - 3),
        (rect.right - 3, rect.bottom - 3),
        ((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2),
    ];
    let root = GetAncestor(target, GA_ROOT);
    let target_root = if root.0.is_null() { target } else { root };
    let mut exposed_samples = 0;
    let mut covered_samples = 0;
    for (x, y) in pts {
        let p = POINT { x, y };
        if MonitorFromPoint(p, MONITOR_DEFAULTTONULL).is_invalid() {
            continue;
        }
        let owner = WindowFromPoint(p);
        if owner.0.is_null() {
            continue;
        }
        let owner_root = GetAncestor(owner, GA_ROOT);
        if owner_root == target_root {
            exposed_samples += 1;
        } else {
            covered_samples += 1;
        }
    }
    Some((exposed_samples, covered_samples))
}

/// Probe whether `target` is currently obscured by some other window.
/// Samples `WindowFromPoint` at the target's center + four corners (insetting
/// 2 px from each corner so we don't catch invisible 1-px frame slop). If two
/// or more samples return a window whose root ancestor isn't `target` itself,
/// we consider the target occluded. Used by the screen-region BitBlt path to
/// warn callers that the bitmap they're about to receive does NOT actually
/// show the target's pixels — it shows whatever's covering it. Without this
/// signal, the BitBlt result is silently misleading (see the regression
/// captured during the autonomous-test journal: a backgrounded Notepad
/// screenshot returned LibreOffice's pixels).
unsafe fn target_is_obscured(target: HWND) -> bool {
    // Threshold of 2 of 5: a single corner being "covered" can be a layered
    // overlay (e.g. the cua-driver agent cursor) that's not actually opaque
    // over the content; we don't want to false-positive on that. Two or more
    // sample points missing means real content is being covered.
    sample_window_visibility(target).is_some_and(|(_, covered)| covered >= 2)
}

fn monitor_bounds() -> Vec<Bounds> {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};

    unsafe extern "system" fn collect(
        _monitor: HMONITOR,
        _hdc: HDC,
        rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let bounds = &mut *(data.0 as *mut Vec<Bounds>);
        if let Some(rect) = rect.as_ref() {
            bounds.push((rect.left, rect.top, rect.right, rect.bottom));
        }
        BOOL(1)
    }

    let mut bounds = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut bounds as *mut Vec<Bounds> as isize),
        );
    }
    bounds
}

/// Whether every pixel of `target` lies on some monitor. The virtual screen's
/// bounding box is not enough: staggered monitors leave gaps in it that BitBlt
/// reads as black. Mirroring drivers can add overlapping pseudo-monitors, so
/// test the union of the rectangles cell by cell rather than summing areas.
fn monitors_cover(target: Bounds, monitors: &[Bounds]) -> bool {
    let (left, top, right, bottom) = target;
    if left >= right || top >= bottom {
        return false;
    }
    let clipped: Vec<Bounds> = monitors
        .iter()
        .map(|&(l, t, r, b)| (l.max(left), t.max(top), r.min(right), b.min(bottom)))
        .filter(|&(l, t, r, b)| l < r && t < b)
        .collect();
    let edges = |pick: fn(&Bounds) -> [i32; 2], low: i32, high: i32| {
        let mut edges: Vec<i32> = clipped.iter().flat_map(pick).collect();
        edges.extend([low, high]);
        edges.sort_unstable();
        edges.dedup();
        edges
    };
    let xs = edges(|r| [r.0, r.2], left, right);
    let ys = edges(|r| [r.1, r.3], top, bottom);
    xs.windows(2).all(|x| {
        ys.windows(2).all(|y| {
            clipped
                .iter()
                .any(|&(l, t, r, b)| l <= x[0] && x[1] <= r && t <= y[0] && y[1] <= b)
        })
    })
}

/// Fallback capture path: BitBlt the desktop DC over the rectangle covered
/// by `hwnd`'s on-screen bounds. Works for UWP / WinUI3 / DirectComposition
/// surfaces that PrintWindow can't reach, as long as the window is on-screen
/// (the daemon's typical case — see module docs).
unsafe fn screenshot_via_screen_region(hwnd: HWND) -> Result<(Vec<u8>, i32, i32, FrameGeometry)> {
    // Under Per-Monitor V2 DPI awareness, GetWindowRect already returns
    // PHYSICAL pixels (coordinate virtualization only applies to
    // DPI-unaware/system-aware processes), and BitBlt operates in physical
    // pixels too — use the rect as-is. Scaling by DPI/96 here would shift
    // and oversize the captured screen region (issue #1879).
    let (geometry, dwm_bounds) = window_geometry(hwnd)
        .map_err(|error| anyhow::anyhow!("screen-region fallback: {error}"))?;
    // Match PrintWindow's DWM crop and the bitmap_to_screen input mapping.
    // Capturing the raw GetWindowRect would include invisible shadow margins
    // and shift clicks derived from the screenshot by those margins.
    let geometry = geometry.cropped(dwm_bounds);
    let physical_left = geometry.left;
    let physical_top = geometry.top;
    let w = geometry.width;
    let h = geometry.height;

    let target = (
        physical_left,
        physical_top,
        physical_left + w,
        physical_top + h,
    );
    if !monitors_cover(target, &monitor_bounds()) {
        bail!(
            "screen-region fallback: window is partly off-screen; bring it fully on-screen first"
        );
    }

    let pixels = blit_screen((physical_left, physical_top, w, h), SRCCOPY, false)
        .map_err(|error| anyhow::anyhow!("screen-region fallback: {error}"))?;
    Ok((pixels, w, h, geometry))
}

fn bgra_to_captured(bgra: Vec<u8>, width: u32, height: u32) -> Result<CapturedImage> {
    RgbaFrame::from_bgra(bgra, width, height).map(CapturedImage::Rgba)
}

/// Capture a window by HWND, returning raw PNG bytes.
pub fn screenshot_window_bytes(hwnd: u64) -> Result<Vec<u8>> {
    screenshot_window_image_with_source(hwnd).and_then(|(image, ..)| image.into_png())
}

/// Capture a window by HWND. Returns `(image, occluded_flag)` — the
/// boolean is `true` when the capture had to fall through to the
/// screen-region BitBlt path AND another window was visibly covering the
/// target at sample time. In that case the bitmap reflects the COVERING
/// window's pixels, not the target's. Callers that surface the image to a
/// user / LLM should attach an explicit warning. See `target_is_obscured`
/// for the sampling heuristic.
pub(crate) fn screenshot_window_image_with_occlusion(hwnd: u64) -> Result<(CapturedImage, bool)> {
    let (image, source, _) = screenshot_window_mapped(hwnd)?;
    Ok((image, source.occluded()))
}

/// Capture a window by HWND as raw RGBA pixels so callers with a size cap
/// (such as `get_window_state`) can downscale and encode once via
/// [`CapturedImage::encode`]. Same backends and fallbacks as
/// [`screenshot_window_bytes`].
pub(crate) fn screenshot_window_image_with_source(
    hwnd: u64,
) -> Result<(CapturedImage, CaptureSource, Option<FrameGeometry>)> {
    let (image, source, geometry) = screenshot_window_mapped(hwnd)?;
    if source.occluded() {
        bail!(
            "cannot capture occluded window 0x{hwnd:x}: screen-region fallback \
               contains covering-window pixels. Call bring_to_front with this \
               window_id and take a fresh snapshot, or use get_desktop_state."
        );
    }
    Ok((image, source, geometry))
}

/// Capture the final input point against the exact source frame. WGC frame
/// dimensions must agree with the window geometry before accepting an origin.
pub(crate) fn screenshot_window_click_target(
    hwnd: u64,
    screen_x: i32,
    screen_y: i32,
) -> Option<(Vec<u8>, f64, f64)> {
    let (image, source, geometry) = screenshot_window_mapped(hwnd).ok()?;
    if source.occluded() {
        return None;
    }
    let (x, y) = geometry?.local_point(screen_x, screen_y)?;
    Some((image.into_png().ok()?, x, y))
}

fn screenshot_window_mapped(
    hwnd: u64,
) -> Result<(CapturedImage, CaptureSource, Option<FrameGeometry>)> {
    // Issue #5783: `WS_EX_LAYERED` windows (the Wails floating ball is one)
    // are not drawn through the ordinary GDI window surface. Calling
    // PrintWindow on them drives the compositor into a path that kills the
    // whole process, so an Err-based fallback below cannot help after the
    // fact. Skip the PrintWindow attempt entirely for those windows and read
    // the composited pixels instead — that is the only truthful image of a
    // layered surface anyway.
    let layered: bool = unsafe {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetWindowLongPtrW, GWL_EXSTYLE, WS_EX_LAYERED,
        };
        let target = HWND(hwnd as *mut _);
        (GetWindowLongPtrW(target, GWL_EXSTYLE) as u32 & WS_EX_LAYERED.0) != 0
    };

    let primary_error = if layered {
        None
    } else {
        match unsafe { screenshot_window_image_with_occlusion_unsafe(hwnd) } {
            Ok(capture) => return Ok(capture),
            Err(primary_error) if primary_error.to_string().contains("minimized window") => {
                return Err(primary_error);
            }
            Err(primary_error) => Some(primary_error),
        }
    };

    {
        // A freshly restored DirectComposition window can temporarily have
        // no usable GDI surface even though DWM is already rendering it.
        // WGC reads the compositor-owned frame and is therefore the right
        // first fallback for this class of capture failure (and the primary
        // path for layered overlays).
        match screenshot_window_via_wgc_checked(hwnd) {
            Ok((pixels, width, height, geometry)) => Ok((
                bgra_to_captured(pixels, width, height)?,
                CaptureSource::Window,
                Some(geometry),
            )),
            Err(wgc_error) => {
                // Headless/virtualized Windows sessions can expose DWM but
                // no WGC-compatible hardware device. Once a window is
                // visible, a desktop-region crop remains a truthful final
                // fallback; report whether another window covered it.
                let target = HWND(hwnd as *mut _);
                let occluded = unsafe { target_is_obscured(target) };
                match unsafe { screenshot_via_screen_region(target) } {
                    Ok((pixels, width, height, geometry)) => Ok((
                        bgra_to_captured(pixels, width as u32, height as u32)?,
                        CaptureSource::Screen { occluded },
                        Some(geometry),
                    )),
                    Err(screen_error) => {
                        let detail = format!(
                            "Windows.Graphics.Capture fallback failed: {wgc_error}; \
                             desktop-region fallback failed: {screen_error}"
                        );
                        match primary_error {
                            Some(primary_error) => Err(primary_error.context(detail)),
                            None => Err(anyhow::anyhow!(detail)),
                        }
                    }
                }
            }
        }
    }
}

/// Capture a window by HWND, returning (base64_png, width, height).
pub fn screenshot_window(hwnd: u64) -> Result<(String, u32, u32)> {
    let png_bytes = screenshot_window_bytes(hwnd)?;
    let (w, h) = {
        if png_bytes.len() < 24 {
            bail!("PNG too small");
        }
        let w = u32::from_be_bytes([png_bytes[16], png_bytes[17], png_bytes[18], png_bytes[19]]);
        let h = u32::from_be_bytes([png_bytes[20], png_bytes[21], png_bytes[22], png_bytes[23]]);
        (w, h)
    };
    Ok((BASE64.encode(&png_bytes), w, h))
}

/// Capture a window that fully covers one monitor straight from the display
/// output via DXGI Desktop Duplication.
///
/// A fullscreen, flip-model Direct3D swap chain (the presentation mode Unity /
/// Unreal games use) is scanned out by the display controller instead of being
/// composed into the window's DWM redirection surface. DWM keeps only an old
/// composed copy, so PrintWindow — and a BitBlt from the window DC — can return
/// a stale frame while the display keeps updating. Desktop Duplication reads
/// the real display image.
///
/// The monitor image is cropped to the same DWM frame the other paths return,
/// so `bitmap_to_screen` maps its pixels. Returns `None` unless the target is
/// shown, unmoved and uncovered both before and after the capture, it covers
/// exactly one monitor, and duplication succeeds, so the caller keeps the
/// PrintWindow / WGC / BitBlt ladder for every other case.
unsafe fn screenshot_via_dxgi_duplication(
    hwnd: HWND,
) -> Option<(Vec<u8>, i32, i32, FrameGeometry)> {
    use cursor_overlay::capture_exclusion::{capture_excluding_overlays, ResidualCheck};
    use windows::Win32::Foundation::RECT;

    let (window, dwm) = window_geometry(hwnd).ok()?;
    let frame = window.cropped(dwm);
    let window_rect = RECT {
        left: window.left,
        top: window.top,
        right: window.left + window.width,
        bottom: window.top + window.height,
    };
    if !covers_its_monitor(hwnd, window_rect) {
        return None;
    }
    let captured = capture_excluding_overlays(&crate::overlay::CaptureExcluder, |overlay| {
        let overlay = overlay.map(|hwnd| HWND(*hwnd as *mut _));
        if !duplication_shows_target(hwnd, frame, overlay) {
            anyhow::bail!("the window is hidden, moved or covered");
        }
        let captured = crate::dxgi_duplication::capture_output_covered_by(window_rect)?;
        if !duplication_shows_target(hwnd, frame, overlay) {
            anyhow::bail!("the window was hidden, moved or covered during the capture");
        }
        Ok((captured, ResidualCheck::Clean))
    });
    let captured = match captured {
        Ok((captured, _)) => captured,
        Err(error) => {
            tracing::debug!(
                target: "cua-driver",
                "screenshot: DXGI Desktop Duplication fast path unavailable: {error:#}"
            );
            return None;
        }
    };
    let monitor = FrameGeometry::from_bounds((
        captured.desktop_rect.left,
        captured.desktop_rect.top,
        captured.desktop_rect.right,
        captured.desktop_rect.bottom,
    ))?;
    let pixels = crop_bgra(
        &captured.bgra,
        captured.width,
        captured.height,
        monitor,
        frame,
    )?;
    tracing::debug!(
        target: "cua-driver",
        "screenshot: captured window via DXGI Desktop Duplication ({}x{})",
        frame.width,
        frame.height
    );
    Some((pixels, frame.width, frame.height, frame))
}

/// Cut `frame` (screen coordinates) out of a tightly packed BGRA image of
/// `source`. `None` when the image is not `source`-sized or `frame` is not
/// inside it.
fn crop_bgra(
    pixels: &[u8],
    width: u32,
    height: u32,
    source: FrameGeometry,
    frame: FrameGeometry,
) -> Option<Vec<u8>> {
    if source.width as u32 != width
        || source.height as u32 != height
        || pixels.len() != width as usize * height as usize * 4
    {
        return None;
    }
    let x = usize::try_from(frame.left.checked_sub(source.left)?).ok()?;
    let y = usize::try_from(frame.top.checked_sub(source.top)?).ok()?;
    let frame_width = frame.width as usize;
    let frame_height = frame.height as usize;
    if x + frame_width > width as usize || y + frame_height > height as usize {
        return None;
    }
    let stride = width as usize * 4;
    let mut cropped = Vec::with_capacity(frame_width * frame_height * 4);
    for row in y..y + frame_height {
        let start = row * stride + x * 4;
        cropped.extend_from_slice(&pixels[start..start + frame_width * 4]);
    }
    Some(cropped)
}

/// True when a display image of `frame` shows `target`: the target is an
/// opaque top-level window that is visible, not minimized or cloaked, still
/// has `frame` as its DWM frame, and no shown window above it in z-order
/// overlaps `frame`. Only `overlay`, the
/// Driver's cursor overlay while it is excluded from capture, is not counted.
unsafe fn duplication_shows_target(
    target: HWND,
    frame: FrameGeometry,
    overlay: Option<HWND>,
) -> bool {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetWindow, GetWindowRect, GA_ROOT, GW_HWNDPREV,
    };

    // A child window can be clipped by its parent or covered by a sibling,
    // which the z-order walk below does not see; only top-level windows.
    let root = GetAncestor(target, GA_ROOT);
    if root != target
        || !window_is_shown(root)
        || !window_is_opaque(root)
        || window_geometry(target)
            .map(|(window, dwm)| window.cropped(dwm))
            .ok()
            != Some(frame)
    {
        return false;
    }
    let mut above = GetWindow(root, GW_HWNDPREV).ok();
    while let Some(window) = above.filter(|window| !window.is_invalid()) {
        above = GetWindow(window, GW_HWNDPREV).ok();
        if Some(window) == overlay || !window_is_shown(window) {
            continue;
        }
        let mut rect = RECT::default();
        if GetWindowRect(window, &mut rect).is_err()
            || (rect.left.max(frame.left) < rect.right.min(frame.left + frame.width)
                && rect.top.max(frame.top) < rect.bottom.min(frame.top + frame.height))
        {
            return false;
        }
    }
    true
}

/// True when `window_rect` covers the whole monitor nearest `hwnd`, the only
/// shape duplication can serve, so other windows skip the overlay exclusion.
unsafe fn covers_its_monitor(hwnd: HWND, window_rect: windows::Win32::Foundation::RECT) -> bool {
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };

    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info).as_bool()
        && crate::dxgi_duplication::rect_covers(window_rect, info.rcMonitor)
}

/// False for a layered or DirectComposition (no redirection bitmap) window, or
/// one with a window region: the display shows whatever lies beneath its
/// transparent or cut-away parts.
unsafe fn window_is_opaque(window: HWND) -> bool {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{GetWindowRgnBox, RGN_ERROR};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, GWL_EXSTYLE, WS_EX_LAYERED, WS_EX_NOREDIRECTIONBITMAP,
    };

    // RGN_ERROR is the only result for a window with no region set; an
    // empty region (NULLREGION) shows nothing of the window at all.
    let mut region = RECT::default();
    let transparent_capable = WS_EX_LAYERED.0 | WS_EX_NOREDIRECTIONBITMAP.0;
    GetWindowLongPtrW(window, GWL_EXSTYLE) as u32 & transparent_capable == 0
        && GetWindowRgnBox(window, &mut region) == RGN_ERROR
}

/// Owns the GDI DC of a window, or of the screen for no window, with a
/// compatible memory DC and selected bitmap for a single `PrintWindow` /
/// `BitBlt` capture so every early return or error path
/// deselects and releases handles in reverse acquisition order.
struct WindowCaptureDc {
    hwnd: Option<HWND>,
    screen_dc: HDC,
    mem_dc: HDC,
    bitmap: Option<HBITMAP>,
    old_bitmap: Option<HGDIOBJ>,
}

impl WindowCaptureDc {
    unsafe fn new(hwnd: Option<HWND>, w: i32, h: i32) -> Result<Self> {
        let screen_dc = match hwnd {
            Some(_) => GetWindowDC(hwnd),
            None => GetDC(None),
        };
        if screen_dc.is_invalid() {
            bail!("window capture: Windows returned an invalid source DC");
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            ReleaseDC(hwnd, screen_dc);
            bail!("window capture: CreateCompatibleDC returned an invalid memory DC");
        }
        let mut capture = Self {
            hwnd,
            screen_dc,
            mem_dc,
            bitmap: None,
            old_bitmap: None,
        };
        capture.replace_bitmap(w, h)?;
        Ok(capture)
    }

    unsafe fn replace_bitmap(&mut self, w: i32, h: i32) -> Result<()> {
        self.release_bitmap();
        let bitmap = CreateCompatibleBitmap(self.screen_dc, w, h);
        if bitmap.is_invalid() {
            bail!("window capture: CreateCompatibleBitmap returned an invalid bitmap ({w}x{h})");
        }
        let old_bitmap = SelectObject(self.mem_dc, bitmap.into());
        if old_bitmap.is_invalid() {
            let _ = DeleteObject(bitmap.into());
            bail!("window capture: SelectObject failed to select capture bitmap ({w}x{h})");
        }
        self.bitmap = Some(bitmap);
        self.old_bitmap = Some(old_bitmap);
        Ok(())
    }

    unsafe fn read_dibits(
        &mut self,
        height: i32,
        pixels: &mut [u8],
        bmi: &mut BITMAPINFO,
    ) -> Result<i32> {
        // GetDIBits requires the bitmap to be deselected from every DC first.
        self.deselect_bitmap();
        let Some(bitmap) = self.bitmap else {
            bail!("window capture: no compatible bitmap allocated");
        };
        Ok(GetDIBits(
            self.mem_dc,
            bitmap,
            0,
            u32::try_from(height)?,
            Some(pixels.as_mut_ptr() as *mut _),
            bmi,
            DIB_RGB_COLORS,
        ))
    }

    unsafe fn deselect_bitmap(&mut self) {
        if let Some(old_bitmap) = self.old_bitmap.take() {
            SelectObject(self.mem_dc, old_bitmap);
        }
    }

    unsafe fn release_bitmap(&mut self) {
        self.deselect_bitmap();
        if let Some(bitmap) = self.bitmap.take() {
            let _ = DeleteObject(bitmap.into());
        }
    }
}

impl Drop for WindowCaptureDc {
    fn drop(&mut self) {
        unsafe {
            self.release_bitmap();
            let _ = DeleteDC(self.mem_dc);
            ReleaseDC(self.hwnd, self.screen_dc);
        }
    }
}

/// Logical `(width, height)` that `PrintWindow` renders into for a DPI-virtualized
/// window (`DPI_AWARENESS_UNAWARE`, including `UNAWARE_GDISCALED`, or
/// `DPI_AWARENESS_SYSTEM_AWARE` with `window_dpi != monitor_dpi`) when called from
/// a Per-Monitor aware thread.
unsafe fn print_window_logical_size(hwnd: HWND, w: i32, h: i32) -> Option<(i32, i32)> {
    use windows::Win32::UI::HiDpi::{
        GetAwarenessFromDpiAwarenessContext, GetDpiForWindow, GetThreadDpiAwarenessContext,
        GetWindowDpiAwarenessContext, DPI_AWARENESS_PER_MONITOR_AWARE, DPI_AWARENESS_SYSTEM_AWARE,
        DPI_AWARENESS_UNAWARE,
    };

    if GetAwarenessFromDpiAwarenessContext(GetThreadDpiAwarenessContext())
        != DPI_AWARENESS_PER_MONITOR_AWARE
    {
        return None;
    }
    if !matches!(
        GetAwarenessFromDpiAwarenessContext(GetWindowDpiAwarenessContext(hwnd)),
        DPI_AWARENESS_UNAWARE | DPI_AWARENESS_SYSTEM_AWARE
    ) {
        return None;
    }
    let monitor = crate::win32::window_monitor_dpi(hwnd)?;
    scale_logical_dims(w, h, GetDpiForWindow(hwnd), monitor)
}

/// Rescale a DPI-virtualized `PrintWindow` BGRA buffer to physical `GetWindowRect`
/// dimensions before applying the physical DWM extended-frame crop.
fn rescale_and_crop_print_window_bgra(
    pixels: Vec<u8>,
    cap_w: i32,
    cap_h: i32,
    geometry: FrameGeometry,
    cropped: FrameGeometry,
) -> Result<(Vec<u8>, i32, i32)> {
    let (pixels, w, h) = if cap_w != geometry.width || cap_h != geometry.height {
        checked_bgra_byte_len(geometry.width, geometry.height).ok_or_else(|| {
            anyhow::anyhow!(
                "window dimensions {}x{} exceed BGRA buffer limit",
                geometry.width,
                geometry.height
            )
        })?;
        // Bilinear (`Triangle`) matches DWM scaling without border ringing and
        // interpolates all four BGRA bytes independently (even with GDI A=0).
        let src = image::ImageBuffer::<image::Rgba<u8>, Vec<u8>>::from_raw(
            u32::try_from(cap_w)?,
            u32::try_from(cap_h)?,
            pixels,
        )
        .ok_or_else(|| anyhow::anyhow!("invalid BGRA buffer ({cap_w}x{cap_h})"))?;
        let resized = image::imageops::resize(
            &src,
            u32::try_from(geometry.width)?,
            u32::try_from(geometry.height)?,
            image::imageops::FilterType::Triangle,
        );
        (resized.into_raw(), geometry.width, geometry.height)
    } else {
        (pixels, geometry.width, geometry.height)
    };
    if cropped == geometry {
        return Ok((pixels, w, h));
    }
    let out = crop_bgra(
        &pixels,
        u32::try_from(w)?,
        u32::try_from(h)?,
        geometry,
        cropped,
    )
    .ok_or_else(|| anyhow::anyhow!("DWM crop outside captured window frame"))?;
    Ok((out, cropped.width, cropped.height))
}

/// True when `window` is visible, not minimized and not cloaked by DWM.
unsafe fn window_is_shown(window: HWND) -> bool {
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindowVisible};

    let mut cloaked = 0u32;
    IsWindowVisible(window).as_bool()
        && !IsIconic(window).as_bool()
        && DwmGetWindowAttribute(
            window,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
        && cloaked == 0
}

static BLACK_PRINT_WINDOWS: Mutex<BlackPrintWindows> = Mutex::new(BlackPrintWindows::new());

fn black_print_windows() -> MutexGuard<'static, BlackPrintWindows> {
    BLACK_PRINT_WINDOWS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn window_identity(hwnd: HWND) -> Option<WindowIdentity> {
    let mut pid = 0;
    // SAFETY: `pid` outlives the call, which accepts a stale window handle.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    Some(WindowIdentity {
        hwnd: hwnd.0 as u64,
        pid,
        process_started: crate::win32::apps::process_started(pid)?,
    })
}

/// A window's pixels read from the compositor rather than its GDI surface.
struct CompositedFrame {
    bgra: Vec<u8>,
    width: u32,
    height: u32,
    source: CaptureSource,
    geometry: FrameGeometry,
}

impl CompositedFrame {
    /// Whether these are the window's own, visible pixels: a black or covered
    /// frame says nothing about what `PrintWindow` misses.
    fn shows_target(&self) -> bool {
        !self.source.occluded() && !is_mostly_black_bgra(&self.bgra)
    }

    fn into_captured(self) -> Result<(CapturedImage, CaptureSource, Option<FrameGeometry>)> {
        Ok((
            bgra_to_captured(self.bgra, self.width, self.height)?,
            self.source,
            Some(self.geometry),
        ))
    }
}

/// Read a window that `PrintWindow` renders black, as it does for
/// DirectComposition-backed surfaces. Recovery order:
///   1. WGC (occlusion-immune; works for UWP).
///   2. Screen-region BitBlt (works when target is on-screen and
///      not covered).
///
/// The WGC-first ordering covers backgrounded UWP targets the
/// screen-region path mishandles (returns covering window's pixels).
unsafe fn composited_window_frame(hwnd: HWND) -> Result<CompositedFrame> {
    let hwnd_raw = hwnd.0 as u64;
    match screenshot_window_via_wgc_checked(hwnd_raw) {
        Ok((bgra, width, height, geometry)) => {
            return Ok(CompositedFrame {
                bgra,
                width,
                height,
                source: CaptureSource::Window,
                geometry,
            });
        }
        Err(e) => {
            tracing::warn!(
                target: "cua-driver",
                "screenshot: PrintWindow returned black AND WGC failed for hwnd 0x{hwnd_raw:x}: {e}; \
                 trying screen-region BitBlt next."
            );
        }
    }
    let occluded = target_is_obscured(hwnd);
    let (bgra, width, height, geometry) = screenshot_via_screen_region(hwnd)?;
    Ok(CompositedFrame {
        bgra,
        width: width as u32,
        height: height as u32,
        source: CaptureSource::Screen { occluded },
        geometry,
    })
}

unsafe fn screenshot_window_image_with_occlusion_unsafe(
    hwnd: u64,
) -> Result<(CapturedImage, CaptureSource, Option<FrameGeometry>)> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic};

    let hwnd_raw = hwnd;
    let hwnd = HWND(hwnd as *mut _);

    // Bail loudly on minimized (iconic) windows BEFORE attempting any
    // capture path. On Windows, `GetWindowRect` on an iconic HWND returns
    // the off-screen "iconic position" (typically `(-32000, -32000,
    // -31840, -31972)` i.e. w=160, h=28, both positive) and `PrintWindow`
    // paints nothing into the bitmap. The result is a heavily-compressed
    // all-black ~28x160 PNG (~300 bytes) that an upstream agent can't tell
    // apart from a real "blank screen" capture — wasting model turns
    // retrying against a window that's literally minimized to the taskbar.
    //
    // The WGC sibling path at `wgc.rs:58` already short-circuits this case;
    // the GDI/PrintWindow fallback below + the screen-region BitBlt fallback
    // both happily produced the degenerate PNG. Guarding here covers both
    // and matches the WGC error shape so callers can `list_windows` and
    // restore the window before retrying.
    if IsIconic(hwnd).as_bool() {
        bail!(
            "cannot capture minimized window 0x{hwnd_raw:x}: it has no \
             rendered content. Call bring_to_front with this window_id to \
             restore it first. The PrintWindow GDI path and the screen-region \
             BitBlt fallback both return an all-black bitmap for iconic \
             windows."
        );
    }

    // A fullscreen, flip-model Direct3D window (games) bypasses DWM
    // composition: it is scanned out directly by the display controller, so
    // DWM's copy of the window stays frozen at the last composed frame.
    // PrintWindow and a BitBlt from the window DC then return that stale frame
    // while the screen keeps updating. Capture the real display image first.
    if let Some((pixels, w, h, geometry)) = screenshot_via_dxgi_duplication(hwnd) {
        return Ok((
            bgra_to_captured(pixels, w as u32, h as u32)?,
            CaptureSource::Screen { occluded: false },
            Some(geometry),
        ));
    }

    // CUA-542 routing: for known XAML / WinUI3 / UWP targets, the
    // PrintWindow GDI path returns black (DirectComposition isn't in
    // the GDI back-buffer). We try Windows.Graphics.Capture (WGC)
    // first — that's the only API that returns the target's actual
    // composited pixels even when it's occluded by another window
    // (the Calculator-behind-terminal regression captured in the
    // autonomous-test journal). On older Windows / GPU stalls / cloaked
    // windows WGC may fail; fall back to the screen-region BitBlt
    // path, then to PrintWindow as a last resort.
    if crate::input::is_xaml_host_hwnd(hwnd_raw) {
        match screenshot_window_via_wgc_checked(hwnd_raw) {
            Ok((pixels, w, h, geometry)) => {
                return Ok((
                    bgra_to_captured(pixels, w, h)?,
                    CaptureSource::Window, // WGC reads target's own pixels — never occluded by definition
                    Some(geometry),
                ));
            }
            Err(e) => {
                tracing::warn!(
                    target: "cua-driver",
                    "screenshot: WGC failed for XAML target hwnd 0x{hwnd_raw:x}: {e}; \
                     falling back to screen-region BitBlt (may be occluded)."
                );
            }
        }
        let occluded = target_is_obscured(hwnd);
        match screenshot_via_screen_region(hwnd) {
            Ok((pixels, w, h, geometry)) => {
                return Ok((
                    bgra_to_captured(pixels, w as u32, h as u32)?,
                    CaptureSource::Screen { occluded },
                    Some(geometry),
                ));
            }
            Err(e) => {
                // Screen-region failed — fall through and try PrintWindow as a
                // last resort so the caller at least gets *something*.
                tracing::warn!(
                    target: "cua-driver",
                    "screenshot: XAML target screen-region path failed: {e}; \
                     falling back to PrintWindow (likely all-black)."
                );
            }
        }
    }

    // Size the capture buffer to the WHOLE window (GetWindowRect), not
    // just the client area (GetClientRect). PrintWindow draws the entire
    // window at 1:1 starting at (0,0) — if the buffer is sized to the
    // client area only, anything in the non-client region clips. The
    // surprising case is VCL/SAL dialogs (LibreOffice's "Document
    // Recovery", any of its Confirmation modals): VCL puts the bottom
    // button strip OUTSIDE the standard Win32 client area, so a
    // client-sized buffer loses the Save/Cancel/OK row at the bottom.
    // Window-sized buffer captures title bar + body + non-client trim
    // correctly.
    //
    // Under Per-Monitor V2 DPI awareness, GetWindowRect returns PHYSICAL
    // pixels — the same unit GetWindowDC and PrintWindow/BitBlt work in for
    // non-virtualized windows. Use those dimensions as-is for non-virtualized
    // windows; scaling by DPI/96 would allocate an oversized bitmap with the
    // content in its top-left corner and a black margin around it (issue #1879).
    // It also kept the DWMWA_EXTENDED_FRAME_BOUNDS crop below (physical pixels)
    // from matching the bitmap.
    // For DPI-virtualized windows (issue #9832), PrintWindow renders at
    // window_dpi rather than monitor_dpi; capture at logical dimensions and
    // rescale to physical GetWindowRect pixels before the physical DWM crop.
    let mut win_rect = RECT::default();
    GetWindowRect(hwnd, &mut win_rect)?;
    let geometry =
        FrameGeometry::from_bounds((win_rect.left, win_rect.top, win_rect.right, win_rect.bottom))
            .ok_or_else(|| anyhow::anyhow!("Window has invalid bounds"))?;
    let window_size = (geometry.width, geometry.height);
    let window = window_identity(hwnd);
    if window.is_some_and(|w| black_print_windows().contains(w, window_size, Instant::now())) {
        match composited_window_frame(hwnd) {
            Ok(frame) if frame.shows_target() => return frame.into_captured(),
            _ => black_print_windows().forget(hwnd_raw),
        }
    }
    let physical_byte_len =
        checked_bgra_byte_len(geometry.width, geometry.height).ok_or_else(|| {
            anyhow::anyhow!(
                "window dimensions {}x{} exceed BGRA buffer limit",
                geometry.width,
                geometry.height
            )
        })?;
    let (mut w, mut h, mut byte_len) =
        print_window_logical_size(hwnd, geometry.width, geometry.height)
            .and_then(|(lw, lh)| checked_bgra_byte_len(lw, lh).map(|len| (lw, lh, len)))
            .unwrap_or((geometry.width, geometry.height, physical_byte_len));

    let mut gdi = WindowCaptureDc::new(Some(hwnd), w, h)?;

    let pw_ok = PrintWindow(hwnd, gdi.mem_dc, PW_RENDERFULLCONTENT);
    if !pw_ok.as_bool() {
        if w != geometry.width || h != geometry.height {
            (w, h, byte_len) = (geometry.width, geometry.height, physical_byte_len);
            gdi.replace_bitmap(w, h)?;
        }
        BitBlt(gdi.mem_dc, 0, 0, w, h, Some(gdi.screen_dc), 0, 0, SRCCOPY)?;
    }

    // Compute the DWM-extended-frame bounds. On Win10+ the OS draws an
    // invisible drop-shadow margin around every top-level window that
    // GetWindowRect counts in its dimensions but PrintWindow does NOT
    // actually paint into — leaving a black trim around the body in the
    // captured bitmap (except the title bar, which spans the full width
    // and so doesn't pick up the artifact). DWMWA_EXTENDED_FRAME_BOUNDS
    // returns the rectangle WITHOUT the shadow margin. We compute the
    // offsets relative to GetWindowRect and crop the bitmap below.
    //
    // Best-effort: if the DWM call fails (e.g. very old Windows, hooked
    // by some shell extension), we keep the full-window bitmap as-is —
    // user sees a small dark border but no clipping.
    let dwm_rect: Option<RECT> = {
        use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
        let mut r = RECT::default();
        let hr = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut r as *mut _ as *mut _,
            std::mem::size_of::<RECT>() as u32,
        );
        hr.ok().map(|_| r)
    };

    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: byte_len,
            ..Default::default()
        },
        bmiColors: [RGBQUAD::default(); 1],
    };

    let mut pixels = vec![0u8; byte_len as usize];
    let ok = gdi.read_dibits(h, &mut pixels, &mut bmi)?;
    drop(gdi);

    if ok != h {
        bail!("window capture: GetDIBits copied {ok} of {h} scanlines");
    }

    // Crop the bitmap to the DWM extended-frame bounds (computed above)
    // to remove the invisible-shadow margin PrintWindow doesn't paint.
    // Skipped on the DWM-failed branch — caller sees a thin dark trim
    // around the body but the body itself is intact.
    //
    // INSET: DWMWA_EXTENDED_FRAME_BOUNDS reports the rect WITHOUT the
    // invisible shadow margin, but Win11 dialogs paint a 1-2 px dark
    // stroke at the rounded-corner edge that ends up at the very edge
    // of the DWM-extended-frame rect. The visual artifact is a thin
    // black hairline along (typically) the bottom or right edge of the
    // captured bitmap. A 1-px inset on each side removes the hairline
    // without losing actual UI content — anything that close to the
    // edge is window-frame chrome, not content.
    let cropped_geometry =
        geometry.cropped(dwm_rect.map(|dwm| (dwm.left, dwm.top, dwm.right, dwm.bottom)));
    let (pixels, w, h) =
        rescale_and_crop_print_window_bgra(pixels, w, h, geometry, cropped_geometry)?;

    // CUA-542: detect the all-black bitmap PrintWindow returns for
    // DirectComposition-backed UWP / WinUI3 surfaces.
    if is_mostly_black_bgra(&pixels) {
        let frame = composited_window_frame(hwnd).map_err(|e| {
            anyhow::anyhow!(
                "PrintWindow returned a mostly-black bitmap and no usable \
                 WGC frame was available; screen-region fallback failed: {e}"
            )
        })?;
        if let Some(window) = window.filter(|_| frame.shows_target()) {
            black_print_windows().insert(window, window_size, Instant::now());
        }
        return frame.into_captured();
    }

    // Swap BGRA → RGBA in place and keep raw pixels so `get_window_state`
    // downscales and encodes once; callers that need PNG bytes call
    // `CapturedImage::into_png`. PrintWindow reads from the target's own DC,
    // so the bitmap we return here is the target's pixels even when occluded —
    // no occluded warning needed on this path.
    Ok((
        bgra_to_captured(pixels, w as u32, h as u32)?,
        CaptureSource::Window,
        Some(cropped_geometry),
    ))
}

// NOTE: previously this module carried a hand-rolled
// `write_uncompressed_png` + `write_png_chunk` + `zlib_store` +
// `adler32` + `crc32_ieee` (~110 lines) plus a local
// `encode_bgra_to_png` that used them. All of that is replaced by
// `cua_driver_core::image_utils::encode_bgra_to_png` which goes through
// the `image` crate's PNG encoder — already a workspace dep,
// produces ~5x smaller files than the uncompressed-store path.
//
// Same extraction applies to the four pub helpers below
// (`png_bytes_to_jpeg`, `resize_png_if_needed`, `crosshair_png_bytes`,
// `png_dimensions_pub`). They're now thin re-exports of the shared
// `cua_driver_core::image_utils::*` so all three platform crates call the
// same code. See `CUA_DRIVER_RS_DEDUP_AUDIT.md` for the full audit.

/// Capture the primary display (full screen), returning raw PNG bytes.
pub fn screenshot_display_bytes() -> Result<Vec<u8>> {
    screenshot_display_image()?.into_png()
}

/// Capture the primary display (full screen) as raw RGBA pixels so callers
/// with a size cap (such as `get_desktop_state`) can downscale and encode once.
pub(crate) fn screenshot_display_image() -> Result<CapturedImage> {
    unsafe {
        // Under Per-Monitor V2 DPI awareness, GetSystemMetrics returns
        // PHYSICAL pixels — the same unit BitBlt captures in. Scaling by
        // DPI/96 would allocate an oversized bitmap with black margins
        // (issue #1879).
        let w = GetSystemMetrics(SM_CXSCREEN);
        let h = GetSystemMetrics(SM_CYSCREEN);
        if w <= 0 || h <= 0 {
            bail!("Could not get screen metrics");
        }
        // Fullscreen flip-model Direct3D content is scanned out without
        // passing through DWM's redirection surface, so the GDI BitBlt below
        // can return a stale desktop image. When the foreground window covers
        // the primary monitor, prefer the real display image via DXGI Desktop
        // Duplication. Any other desktop is composed by DWM and goes straight
        // to BitBlt, so it does not wait on duplication for a presented frame.
        use windows::Win32::Foundation::RECT;
        use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowRect};
        let primary_rect = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        let mut foreground_rect = RECT::default();
        let fullscreen_foreground = GetWindowRect(GetForegroundWindow(), &mut foreground_rect)
            .is_ok()
            && crate::dxgi_duplication::rect_covers(foreground_rect, primary_rect);
        if let Some(captured) = fullscreen_foreground
            .then(|| crate::dxgi_duplication::capture_output_covered_by(primary_rect).ok())
            .flatten()
        {
            if captured.width as i32 == w && captured.height as i32 == h {
                return bgra_to_captured(captured.bgra, captured.width, captured.height);
            }
        }
        let pixels = blit_screen((0, 0, w, h), SRCCOPY, false)?;
        bgra_to_captured(pixels, w as u32, h as u32)
    }
}

/// One frame of desktop video: every monitor, with layered windows and the
/// real pointer. Always GDI: opening a duplication for each frame would not
/// keep up.
pub(crate) fn screenshot_virtual_desktop() -> Result<CapturedImage> {
    // The recorder calls this from a thread of its own.
    crate::dpi::use_per_monitor_v2_for_current_thread().map_err(anyhow::Error::msg)?;
    unsafe {
        let [x, y, w, h] = [
            SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN,
            SM_CXVIRTUALSCREEN,
            SM_CYVIRTUALSCREEN,
        ]
        .map(|metric| GetSystemMetrics(metric));
        if w <= 0 || h <= 0 {
            bail!("Could not get virtual desktop metrics");
        }
        let pixels = blit_screen((x, y, w, h), SRCCOPY | CAPTUREBLT, true)?;
        bgra_to_captured(pixels, w as u32, h as u32)
    }
}

/// Copy a screen rectangle, `(x, y, width, height)` in physical pixels, as
/// top-down BGRA.
unsafe fn blit_screen(
    (x, y, w, h): (i32, i32, i32, i32),
    operation: ROP_CODE,
    pointer: bool,
) -> Result<Vec<u8>> {
    let mut gdi = WindowCaptureDc::new(None, w, h)?;
    if let Err(error) = BitBlt(gdi.mem_dc, 0, 0, w, h, Some(gdi.screen_dc), x, y, operation) {
        if let Some(why) = crate::diagnostics::desktop_unavailable() {
            bail!("{} (BitBlt: {error})", why.message());
        }
        bail!("desktop capture: BitBlt failed: {error}");
    }
    if pointer {
        draw_pointer(gdi.mem_dc, x, y);
    }
    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: (w * h * 4) as u32,
            ..Default::default()
        },
        bmiColors: [RGBQUAD::default(); 1],
    };
    let mut pixels = vec![0u8; (w * h * 4) as usize];
    let copied = gdi.read_dibits(h, &mut pixels, &mut bmi)?;
    if copied != h {
        bail!("desktop capture: GetDIBits copied {copied} of {h} scanlines");
    }
    Ok(pixels)
}

/// Draw the pointer, when it is shown, on a copy of the screen whose origin is
/// `(x, y)`. BitBlt never includes it. A frame without it is still a frame, so
/// a failure draws nothing.
unsafe fn draw_pointer(dc: HDC, x: i32, y: i32) {
    let mut cursor = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    if GetCursorInfo(&mut cursor).is_err() || cursor.flags.0 & CURSOR_SHOWING.0 == 0 {
        return;
    }
    let mut icon = ICONINFO::default();
    if GetIconInfo(cursor.hCursor.into(), &mut icon).is_err() {
        return;
    }
    let _ = DrawIconEx(
        dc,
        cursor.ptScreenPos.x - icon.xHotspot as i32 - x,
        cursor.ptScreenPos.y - icon.yHotspot as i32 - y,
        cursor.hCursor.into(),
        0,
        0,
        0,
        None,
        DI_NORMAL,
    );
    // GetIconInfo hands over copies of both bitmaps.
    let _ = DeleteObject(icon.hbmMask.into());
    let _ = DeleteObject(icon.hbmColor.into());
}

/// Capture the primary display for the agent as raw RGBA pixels, with the
/// Driver's own cursor overlay kept out of the pixels, and report how that went.
pub(crate) fn screenshot_display_image_excluding_overlay() -> Result<(
    CapturedImage,
    cursor_overlay::capture_exclusion::AgentOverlayCapture,
)> {
    use cursor_overlay::capture_exclusion::{capture_excluding_overlays, ResidualCheck};
    capture_excluding_overlays(&crate::overlay::CaptureExcluder, |_| {
        Ok((screenshot_display_image()?, ResidualCheck::Clean))
    })
}

/// Capture the primary display for the agent, with the Driver's own cursor
/// overlay kept out of the pixels, and report how that went.
pub fn screenshot_display_bytes_excluding_overlay() -> Result<(
    Vec<u8>,
    cursor_overlay::capture_exclusion::AgentOverlayCapture,
)> {
    let (image, overlay_capture) = screenshot_display_image_excluding_overlay()?;
    Ok((image.into_png()?, overlay_capture))
}

/// Capture primary display, returning (base64_png, width, height).
pub fn screenshot_display() -> Result<(String, u32, u32)> {
    let png_bytes = screenshot_display_bytes()?;
    let (w, h) = cua_driver_core::image_utils::png_dimensions(&png_bytes)?;
    Ok((BASE64.encode(&png_bytes), w, h))
}

// PNG/JPEG/resize/crosshair helpers — re-exports of the shared
// `cua_driver_core::image_utils` module. The previous file-local copies were
// near-identical to the macOS and Linux versions; the dedup-audit
// (2026-05) moved them all to one place.

/// Convert PNG bytes to JPEG at the given quality (1–95).
pub fn png_bytes_to_jpeg(png_bytes: &[u8], quality: u8) -> Result<Vec<u8>> {
    cua_driver_core::image_utils::png_bytes_to_jpeg(png_bytes, quality)
}

/// Downscale `png_bytes` so neither dimension exceeds `max_dim`.
/// If `max_dim == 0` or the image already fits, returns a copy of the
/// original bytes unchanged.
pub fn resize_png_if_needed(png_bytes: &[u8], max_dim: u32) -> Result<Vec<u8>> {
    cua_driver_core::image_utils::resize_png_if_needed(png_bytes, max_dim)
}

/// Parse width and height from a PNG IHDR chunk.
///
/// Suffixed `_pub` because an older private `png_dimensions` predated
/// the `_pub` export; the public alias is what callers use today.
pub fn png_dimensions_pub(data: &[u8]) -> Result<(u32, u32)> {
    cua_driver_core::image_utils::png_dimensions(data)
}

#[cfg(test)]
mod video_frame_tests {
    use super::*;

    /// BitBlt leaves the pointer out, so a video frame has to add it.
    #[test]
    #[ignore = "moves the pointer of an interactive desktop"]
    fn live_video_frame_spans_every_monitor_and_shows_the_pointer() {
        use windows::Win32::UI::WindowsAndMessaging::SetCursorPos;

        let frame = screenshot_virtual_desktop().unwrap().into_rgba().unwrap();
        unsafe {
            assert_eq!(
                (frame.width as i32, frame.height as i32),
                (
                    GetSystemMetrics(SM_CXVIRTUALSCREEN),
                    GetSystemMetrics(SM_CYVIRTUALSCREEN)
                )
            );
            SetCursorPos(200, 200).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(300));
            let mut cursor = CURSORINFO {
                cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };
            GetCursorInfo(&mut cursor).unwrap();
            // A desktop without a mouse hides it.
            let shown = cursor.flags.0 & CURSOR_SHOWING.0 != 0;
            eprintln!("pointer shown: {shown}");
            let around = (136, 136, 128, 128);
            let without = blit_screen(around, SRCCOPY | CAPTUREBLT, false).unwrap();
            let with = blit_screen(around, SRCCOPY | CAPTUREBLT, true).unwrap();
            assert_eq!(with != without, shown);
        }
    }
}

#[cfg(test)]
mod duplication_crop_tests {
    use super::{crop_bgra, FrameGeometry};

    fn geometry(left: i32, top: i32, right: i32, bottom: i32) -> FrameGeometry {
        FrameGeometry::from_bounds((left, top, right, bottom)).unwrap()
    }

    #[test]
    fn crop_keeps_the_dwm_frame_of_a_monitor_on_the_left() {
        // A 4x3 monitor at x = -4 whose pixel bytes are its index; the frame
        // is the 1 px inset DWM crop that bitmap_to_screen maps from.
        let monitor = geometry(-4, 0, 0, 3);
        let pixels: Vec<u8> = (0..12u8).flat_map(|i| [i; 4]).collect();
        let cropped = crop_bgra(&pixels, 4, 3, monitor, geometry(-3, 1, -1, 2)).unwrap();
        assert_eq!(cropped, [[5u8; 4], [6u8; 4]].concat());
    }

    #[test]
    fn crop_rejects_a_frame_outside_the_monitor_or_a_mismatched_image() {
        let monitor = geometry(0, 0, 4, 3);
        let pixels = vec![0u8; 4 * 3 * 4];
        assert_eq!(
            crop_bgra(&pixels, 4, 3, monitor, geometry(-1, 0, 4, 3)),
            None
        );
        assert_eq!(
            crop_bgra(&pixels, 4, 3, monitor, geometry(0, 0, 5, 3)),
            None
        );
        assert_eq!(
            crop_bgra(&pixels, 5, 3, monitor, geometry(0, 0, 4, 3)),
            None
        );
    }
}

#[cfg(test)]
mod wgc_validation_tests {
    use super::{monitors_cover, normalize_wgc_frame, validate_wgc_frame, FrameGeometry};

    #[test]
    fn screen_region_must_lie_on_real_monitors() {
        // A 1920x1080 primary beside a 1280x1024 secondary that starts 200 px
        // lower leaves a gap above the secondary inside the virtual screen.
        let monitors = [(0, 0, 1920, 1080), (1920, 200, 3200, 1224)];
        assert!(monitors_cover((100, 100, 900, 700), &monitors));
        assert!(monitors_cover((1800, 300, 2200, 900), &monitors));
        assert!(!monitors_cover((1800, 100, 2200, 600), &monitors));
        assert!(!monitors_cover((-10, 100, 500, 600), &monitors));
        assert!(!monitors_cover((100, 100, 900, 700), &[]));
    }

    #[test]
    fn overlapping_monitors_neither_double_count_nor_hide_a_gap() {
        // A mirroring pseudo-monitor duplicates the primary's rectangle.
        let mirrored = [(0, 0, 1920, 1080), (0, 0, 1920, 1080)];
        assert!(monitors_cover((100, 100, 900, 700), &mirrored));
        // The doubled 920 px overlap must not stand in for the 920 px strip
        // right of x = 1920 that no monitor covers.
        assert!(!monitors_cover((1000, 100, 2840, 600), &mirrored));
        assert!(monitors_cover(
            (500, 100, 1500, 600),
            &[(0, 0, 1200, 1080), (800, 0, 1920, 1080)]
        ));
    }

    #[test]
    fn black_frames_do_not_depend_on_alpha() {
        assert_eq!(
            validate_wgc_frame(&[0, 0, 0, 0, 0, 0, 0, 255], 2, 1)
                .unwrap_err()
                .to_string(),
            "WGC returned an entirely RGB-black frame"
        );
    }

    #[test]
    fn sparse_nonblack_content_is_preserved() {
        let mut pixels = vec![0; 4096 * 4];
        pixels[4 * 2049 + 2] = 1;
        assert!(validate_wgc_frame(&pixels, 64, 64).is_ok());
    }

    #[test]
    fn malformed_frames_are_rejected() {
        for (pixels, width, height) in [
            (&[][..], 0, 0),
            (&[1, 2, 3][..], 1, 1),
            (&[1, 2, 3, 4][..], 2, 1),
            (&[][..], u32::MAX, u32::MAX),
        ] {
            assert_eq!(
                validate_wgc_frame(pixels, width, height)
                    .unwrap_err()
                    .to_string(),
                "WGC returned invalid BGRA dimensions or buffer length"
            );
        }
    }

    #[test]
    fn whole_window_and_dwm_frames_share_the_input_origin() {
        let window = FrameGeometry::from_bounds((100, 200, 108, 206)).unwrap();
        let dwm = Some((102, 200, 106, 205));
        for (width, height, first_pixel) in [(8, 6, 12), (4, 5, 6)] {
            let pixels = (0..width * height)
                .flat_map(|index| [index as u8 + 1, 0, 0, 255])
                .collect();
            let (pixels, width, height, geometry) =
                normalize_wgc_frame(pixels, width, height, window, dwm).unwrap();
            assert_eq!((width, height), (2, 3));
            assert_eq!((geometry.left, geometry.top), (103, 201));
            assert_eq!(&pixels[..4], &[first_pixel, 0, 0, 255]);
            assert_eq!(geometry.local_point(103, 201), Some((0.0, 0.0)));
        }
    }

    #[test]
    fn unknown_wgc_dimensions_do_not_invent_an_origin() {
        let window = FrameGeometry::from_bounds((100, 200, 108, 206)).unwrap();
        let error = normalize_wgc_frame(vec![255; 3 * 2 * 4], 3, 2, window, None).unwrap_err();
        assert_eq!(
            error.to_string(),
            "WGC frame dimensions do not match current window bounds"
        );
    }

    #[test]
    fn colored_border_does_not_hide_black_capture_content() {
        let window = FrameGeometry::from_bounds((0, 0, 5, 5)).unwrap();
        let mut pixels = vec![0; 5 * 5 * 4];
        pixels[0] = 1;
        let error = normalize_wgc_frame(pixels, 5, 5, window, Some((0, 0, 5, 5))).unwrap_err();
        assert_eq!(
            error.to_string(),
            "WGC returned an entirely RGB-black frame"
        );
    }
}

#[cfg(test)]
mod dpi_virtualized_capture_tests {
    use super::{rescale_and_crop_print_window_bgra, scale_logical_dims, FrameGeometry};

    #[test]
    fn logical_dims_scale_for_mismatched_dpi() {
        assert_eq!(
            scale_logical_dims(1100, 575, 96, (120, 120)),
            Some((880, 460))
        );
        assert_eq!(
            scale_logical_dims(800, 600, 144, (96, 96)),
            Some((1200, 900))
        );
        assert_eq!(scale_logical_dims(1080, 564, 120, (120, 120)), None);
        assert_eq!(scale_logical_dims(i32::MAX, 575, 192, (96, 96)), None);
    }

    #[test]
    fn dpi_virtualized_capture_aligns_after_rescale_and_dwm_crop() {
        // 125% normal window (#9832): 1100x575 physical, 880x460 logical, 1080x564 DWM-cropped.
        let geometry = FrameGeometry::from_bounds((100, 100, 1200, 675)).unwrap();
        let cropped = geometry.cropped(Some((109, 100, 1191, 666)));
        let (lw, lh) = scale_logical_dims(geometry.width, geometry.height, 96, (120, 120)).unwrap();
        let mut bgra = vec![20u8; (lw * lh * 4) as usize];
        let marker = [30, 180, 240, 0]; // A=0 matches GDI PrintWindow output.
        for y in 160..180 {
            for x in 80..120 {
                let off = (y * lw as usize + x) * 4;
                bgra[off..off + 4].copy_from_slice(&marker);
            }
        }
        let (out, w, h) =
            rescale_and_crop_print_window_bgra(bgra, lw, lh, geometry, cropped).unwrap();
        assert_eq!((w, h), (1080, 564));
        let (sx, sy) = cropped.local_point(225, 312).unwrap();
        let off = (sy as usize * w as usize + sx as usize) * 4;
        assert_eq!(&out[off..off + 4], &marker);

        // Non-virtualized capture passes through without resampling.
        let g = FrameGeometry::from_bounds((10, 20, 18, 26)).unwrap();
        let c = g.cropped(Some((11, 20, 17, 25)));
        let raw: Vec<u8> = (0..48u8).flat_map(|i| [i, i * 2, i * 3, 255]).collect();
        let (out, w, h) = rescale_and_crop_print_window_bgra(raw.clone(), 8, 6, g, c).unwrap();
        assert_eq!((w, h), (4, 3));
        assert_eq!(&out[..4], &raw[10 * 4..10 * 4 + 4]);
    }
}

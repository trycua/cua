// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows.Graphics.Capture (WGC) backend for window screenshots.
//!
//! Used when PrintWindow returns black (UWP / DirectComposition) AND/OR
//! when the target window is occluded by another window. WGC captures
//! the window's own composited frames out of DWM regardless of z-order,
//! which is the only correct way to screenshot UWP apps like Calculator
//! when they're behind the user's terminal.
//!
//! Constraints:
//! - Minimum OS: Windows 10 version 1903 (~April 2019). ~100% of users
//!   today; we surface a structured error on older builds.
//! - Cannot capture **minimized** windows. They have no rendered content.
//!   `get_window_state` still returns the UIA tree for a minimized target
//!   (the screenshot is reported unavailable). We surface this as an
//!   error with the recommended fallback.
//! - First call per process pays ~50ms for D3D11 device creation +
//!   COM activation factory lookup. Subsequent calls don't cache the
//!   device — could be optimized later, but a single-shot screenshot
//!   tool isn't the place to fight that.

pub mod live;

use anyhow::{bail, Context, Result};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use windows::{
    core::Interface,
    Foundation::TypedEventHandler,
    Graphics::{
        Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession},
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
    },
    Win32::{
        Foundation::HWND,
        Graphics::{
            Direct3D::{
                D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP,
                D3D_FEATURE_LEVEL_11_0,
            },
            Direct3D11::{
                D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
                D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
                D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
            },
            Dxgi::IDXGIDevice,
        },
        System::Com::CoIncrementMTAUsage,
        System::WinRT::{
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            Graphics::Capture::IGraphicsCaptureItemInterop,
        },
        UI::WindowsAndMessaging::IsIconic,
    },
};

/// Capture a window via WGC, returning BGRA pixels + (width, height).
/// Caller is responsible for encoding to PNG (or whatever format) via
/// `cua_driver_core::image_utils::encode_bgra_to_png`.
pub fn screenshot_window_via_wgc(hwnd: u64) -> Result<(Vec<u8>, u32, u32)> {
    capture_once(hwnd, D3D_DRIVER_TYPE_HARDWARE)
}

/// WARP isolates capture/readback from a broken virtual or hardware D3D driver.
/// It still captures the target's own DWM surface, including covered windows.
pub fn screenshot_window_via_wgc_software(hwnd: u64) -> Result<(Vec<u8>, u32, u32)> {
    capture_once(hwnd, D3D_DRIVER_TYPE_WARP)
}

/// Capture on a thread of its own. The caller's thread may belong to a
/// single-threaded apartment, whose objects are served only while it pumps
/// messages, and it blocks here. A thread that joins no apartment uses the
/// process's multithreaded one, like the live feed.
fn capture_once(hwnd: u64, driver_type: D3D_DRIVER_TYPE) -> Result<(Vec<u8>, u32, u32)> {
    // Keeps that apartment for the life of the process. Were it to end with a
    // capture, the activation factories the bindings cache would dangle.
    static MTA: OnceLock<bool> = OnceLock::new();
    // SAFETY: the usage count has no owner thread and is never given back.
    MTA.get_or_init(|| unsafe { CoIncrementMTAUsage() }.is_ok());
    let capture = move || {
        // SAFETY: the HWND is an opaque identifier, and every graphics object
        // is created, used and released on this thread.
        unsafe { wgc_capture_impl(HWND(hwnd as *mut _), driver_type) }
    };
    std::thread::Builder::new()
        .name("cua-wgc-capture".into())
        .spawn(capture)
        .context("start the capture thread")?
        .join()
        .map_err(|_| anyhow::anyhow!("the capture thread panicked"))?
}

/// How long one capture waits for its frame.
const FRAME_WAIT: Duration = Duration::from_millis(1500);
/// Longest trust in the frame pool to announce its frame.
const MISSED_FRAME: Duration = Duration::from_millis(250);

/// Frames the pool announced and nobody looked for yet.
#[derive(Default)]
struct FrameSignal {
    arrived: Mutex<bool>,
    wake: Condvar,
}

impl FrameSignal {
    fn raise(&self) {
        *self.arrived.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.wake.notify_one();
    }

    /// Wait for an announcement not waited for before, for at most `left`, and
    /// answer whether there was one.
    fn wait(&self, left: Duration) -> bool {
        let arrived = self.arrived.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut arrived, _) = self
            .wake
            .wait_timeout_while(arrived, left, |arrived| !*arrived)
            .unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *arrived)
    }

    /// The first frame `next` finds, asked at once, on every announcement and
    /// when `limit` is over.
    fn frame<T>(&self, limit: Duration, next: impl FnMut() -> Option<T>) -> Option<T> {
        let pause = |left: Duration| {
            self.wait(left.min(MISSED_FRAME));
        };
        cua_driver_core::pacing::await_until(limit, pause, next)
    }
}

struct WindowCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
}

impl Drop for WindowCapture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

// Resolve the exact HWND before creating a D3D device. An unsupported
// surface cannot be made capturable by switching from hardware to WARP.
unsafe fn capture_item(hwnd: HWND) -> Result<GraphicsCaptureItem> {
    if IsIconic(hwnd).as_bool() {
        bail!(
            "WGC cannot capture a minimized window (no rendered content). \
             Call bring_to_front with this window_id to restore it first. \
             `get_window_state` still returns the \
             UIA tree for a minimized window (the screenshot is reported \
             unavailable)."
        );
    }

    let interop_factory: IGraphicsCaptureItemInterop =
        windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .context("IGraphicsCaptureItemInterop activation factory")?;
    interop_factory.CreateForWindow(hwnd).context(
        "IGraphicsCaptureItemInterop::CreateForWindow failed — \
             requires Win10 1903+ and the target window must exist",
    )
}

unsafe fn create_capture(
    item: &GraphicsCaptureItem,
    driver_type: D3D_DRIVER_TYPE,
    continuous: bool,
) -> Result<WindowCapture> {
    let item_size = item.Size().context("GraphicsCaptureItem::Size")?;
    if item_size.Width <= 0 || item_size.Height <= 0 {
        bail!(
            "WGC item size is {}x{} — target may be hidden/cloaked. \
             Try restoring the window or use UIA.",
            item_size.Width,
            item_size.Height
        );
    }

    if continuous && i64::from(item_size.Width) * i64::from(item_size.Height) > 4096 * 2160 {
        bail!("window exceeds live frame pool budget");
    }

    // 1. D3D11 device — feature level 11.0 + BGRA support (required by WGC).
    let mut d3d_device: Option<ID3D11Device> = None;
    let mut d3d_context: Option<ID3D11DeviceContext> = None;
    D3D11CreateDevice(
        None,
        driver_type,
        windows::Win32::Foundation::HMODULE(std::ptr::null_mut()),
        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        Some(&[D3D_FEATURE_LEVEL_11_0]),
        D3D11_SDK_VERSION,
        Some(&mut d3d_device),
        None,
        Some(&mut d3d_context),
    )
    .with_context(|| {
        format!("D3D11CreateDevice failed ({driver_type:?}, feature-level 11.0 + BGRA)")
    })?;
    let d3d_device = d3d_device.context("D3D11CreateDevice returned a None device")?;
    let d3d_context = d3d_context.context("D3D11CreateDevice returned a None context")?;

    // 2. DXGI device interface for the D3D11 device, then the WinRT
    //    IDirect3DDevice wrapper that GraphicsCaptureFramePool needs.
    let dxgi_device: IDXGIDevice = d3d_device
        .cast()
        .context("ID3D11Device → IDXGIDevice cast")?;
    let inspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)
        .context("CreateDirect3D11DeviceFromDXGIDevice failed")?;
    let direct3d_device: IDirect3DDevice = inspectable
        .cast()
        .context("CreateDirect3D11DeviceFromDXGIDevice → IDirect3DDevice cast")?;

    // 3. Frame pool + capture session.
    //    `CreateFreeThreaded` (not `Create`) — `Create` requires the
    //    calling thread to have a CoreDispatcher/event loop running
    //    for FrameArrived to fire, which a capture thread has not.
    //    `CreateFreeThreaded` raises it on a system thread-pool thread.
    //
    //    Frame count 2 — WGC docs recommend ≥2 to avoid GPU stalls
    //    while the consumer reads the previous frame. We only consume
    //    one but the GPU side is happier with breathing room.
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &direct3d_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        2,
        item_size,
    )
    .context("Direct3D11CaptureFramePool::CreateFreeThreaded")?;
    let session = pool
        .CreateCaptureSession(item)
        .context("Direct3D11CaptureFramePool::CreateCaptureSession")?;

    // 4. Hide the WGC capture indicator (yellow border) if the build
    //    supports it. Available since Win11 (IsBorderRequired property).
    //    Best-effort — older Win10 won't have the setter; ignore failure.
    if !continuous {
        let _ = session.SetIsBorderRequired(false);
    }
    let _ = session.SetIsCursorCaptureEnabled(false);

    Ok(WindowCapture {
        device: d3d_device,
        context: d3d_context,
        session,
        pool,
    })
}

unsafe fn wgc_capture_impl(
    hwnd: HWND,
    driver_type: D3D_DRIVER_TYPE,
) -> Result<(Vec<u8>, u32, u32)> {
    let item = capture_item(hwnd)?;
    let capture = create_capture(&item, driver_type, false)?;
    let d3d_device = &capture.device;
    let d3d_context = &capture.context;
    let pool = &capture.pool;
    // 5. Listen, start the capture, and take the first frame. It is looked for
    //    before every wait: TryGetNextFrame fails while the pool is empty.
    let signal = Arc::new(FrameSignal::default());
    let raised = signal.clone();
    let handler = TypedEventHandler::<Direct3D11CaptureFramePool, _>::new(move |_, _| {
        raised.raise();
        Ok(())
    });
    let arrived = pool
        .FrameArrived(&handler)
        .context("Direct3D11CaptureFramePool::FrameArrived")?;
    capture
        .session
        .StartCapture()
        .context("GraphicsCaptureSession::StartCapture")?;
    let frame = signal.frame(FRAME_WAIT, || pool.TryGetNextFrame().ok());
    let _ = pool.RemoveFrameArrived(arrived);
    let frame = frame.ok_or_else(|| {
        anyhow::anyhow!(
            "WGC TryGetNextFrame returned no frame within 1500 ms — \
         DWM may not be compositing this window (cloaked / not actually \
         rendered)."
        )
    })?;

    // 6. Pull the underlying ID3D11Texture2D out of the WinRT frame
    //    surface via the IDirect3DDxgiInterfaceAccess shim.
    let surface = frame.Surface().context("frame.Surface")?;
    let access: IDirect3DDxgiInterfaceAccess = surface
        .cast()
        .context("IDirect3DSurface → IDirect3DDxgiInterfaceAccess cast")?;
    let frame_texture: ID3D11Texture2D = access
        .GetInterface()
        .context("IDirect3DDxgiInterfaceAccess::GetInterface(ID3D11Texture2D)")?;

    // 7. Create a staging texture we can map for CPU read, copy frame in.
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    frame_texture.GetDesc(&mut desc);
    // During a mode switch the pool can still have its old dimensions.
    // Pixels outside ContentSize are undefined, and a larger frame is clipped.
    let size = frame.ContentSize()?;
    let bytes = crate::capture_scale::checked_bgra_byte_len(size.Width, size.Height)
        .context("invalid WGC frame dimensions")?;
    if (size.Width as u32, size.Height as u32) != (desc.Width, desc.Height) {
        bail!("WGC frame size changed during capture");
    }
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    desc.MiscFlags = 0;
    let mut staging: Option<ID3D11Texture2D> = None;
    d3d_device
        .CreateTexture2D(&desc, None, Some(&mut staging))
        .context("CreateTexture2D(staging)")?;
    let staging = staging.context("CreateTexture2D returned a None texture")?;
    d3d_context.CopyResource(&staging, &frame_texture);

    // 8. Map the staging texture, copy BGRA out row-by-row (RowPitch may
    //     be padded — can't just copy `Width * 4 * Height` straight).
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    d3d_context
        .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        .context("ID3D11DeviceContext::Map")?;
    struct Unmap<'a>(&'a ID3D11DeviceContext, &'a ID3D11Texture2D);
    impl Drop for Unmap<'_> {
        fn drop(&mut self) {
            unsafe { self.0.Unmap(self.1, 0) };
        }
    }
    let _mapping = Unmap(d3d_context, &staging);
    let width = desc.Width as usize;
    let height = desc.Height as usize;
    let stride = mapped.RowPitch as usize;
    if mapped.pData.is_null() || stride < width * 4 || stride > isize::MAX as usize / height {
        bail!("invalid WGC staging texture layout");
    }
    let mut bgra = vec![0u8; bytes as usize];
    let src_base = mapped.pData as *const u8;
    for row in 0..height {
        std::ptr::copy_nonoverlapping(
            src_base.add(row * stride),
            bgra.as_mut_ptr().add(row * width * 4),
            width * 4,
        );
    }

    Ok((bgra, desc.Width, desc.Height))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::time::Instant;

    const HOUR: Duration = Duration::from_secs(3600);

    #[test]
    fn an_announced_frame_ends_the_wait_once() {
        let signal = Arc::new(FrameSignal::default());
        let pool = signal.clone();
        // Before the wait or during it, the announcement is never lost.
        for delay in [Duration::ZERO, Duration::from_millis(20)] {
            let pool = pool.clone();
            let announced = std::thread::spawn(move || {
                std::thread::sleep(delay);
                pool.raise();
            });
            assert!(signal.wait(HOUR));
            announced.join().unwrap();
            // It was waited for, so it wakes no later wait.
            assert!(!signal.wait(Duration::from_millis(5)));
        }
    }

    #[test]
    fn a_frame_is_looked_for_before_every_wait_and_at_the_end() {
        let signal = FrameSignal::default();
        let looks = Cell::new(0);
        // A frame that is already there needs no announcement.
        let started = Instant::now();
        assert_eq!(signal.frame(HOUR, || Some("frame")), Some("frame"));
        // An announced one is found on the next look.
        signal.raise();
        let second = signal.frame(HOUR, || {
            looks.set(looks.get() + 1);
            (looks.get() == 2).then_some("frame")
        });
        assert_eq!((second, looks.get()), (Some("frame"), 2));
        assert!(started.elapsed() < MISSED_FRAME);

        looks.set(0);
        let limit = Duration::from_millis(20);
        let started = Instant::now();
        let missed = signal.frame(limit, || {
            looks.set(looks.get() + 1);
            None::<()>
        });
        assert!(missed.is_none() && started.elapsed() >= limit);
        assert_eq!(looks.get(), 2);
    }
}

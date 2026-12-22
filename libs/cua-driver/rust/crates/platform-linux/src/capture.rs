// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window screenshot on Linux.
//!
//! Strategy (in order of preference) for per-window X11 capture:
//! 1. Persistent MIT-SHM (`shm_get_image`) via x11rb — warm path, no subprocess
//! 2. Persistent plain `XGetImage` via x11rb — still in-process
//! 3. `import -window <xid> png:-` (ImageMagick compatibility fallback)
//!
//! Main-display capture keeps its own dispatch (Wayland cascade → ImageMagick →
//! root `XGetImage`). Wayland-native per-window paths are not routed into XShm.
//!
//! x11rb MIT-SHM API (pinned 0.13.2):
//! - https://docs.rs/x11rb/0.13.2/x11rb/protocol/shm/trait.ConnectionExt.html
//! - https://docs.rs/x11rb/0.13.2/x11rb/protocol/shm/struct.GetImageReply.html
//! - https://docs.rs/x11rb/0.13.2/x11rb/protocol/shm/struct.CreateSegmentReply.html
//!
//! Request order: `shm_query_version().reply()` before any other SHM call;
//! `generate_id`; `shm_create_segment(seg, size, false).reply()` → `OwnedFd`;
//! map FD; `shm_get_image(..., seg, 0).reply()` writes into mapped memory;
//! `shm_detach(seg)` on replacement/drop.

use crate::routes::LinuxCapture as _;
use anyhow::{anyhow, bail, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use cua_driver_core::image_utils::{CapturedImage, RgbaFrame};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{Format, ImageOrder, Setup, VisualClass, Visualtype};

// A window observation carries both its pixels and the basis used for
// coordinates. There is no implicit conversion from a desktop capture.

use crate::inventory::{self, Provider, WindowKey, WindowRecord};
use crate::layout::LayoutSnapshot;
use crate::routes::{first_route, DisplayRoute, WindowRoute};
use anyhow::ensure;
use cua_driver_contract::{AgentOverlayCapture, CaptureEvidence};
use cua_driver_core::capture_runtime::NativeActionDimensions;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CaptureRefusal {
    Identity,
    Occluded,
    Spanning,
    Scale,
    Changed,
    Minimized,
    Unavailable,
}

impl CaptureRefusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::Identity => "surface_identity_unproven",
            Self::Occluded => "window_occluded",
            Self::Spanning => "window_spans_outputs",
            Self::Scale => "capture_scale_mismatch",
            Self::Changed => "layout_changed",
            Self::Minimized => "window_minimized",
            Self::Unavailable => "capture_unavailable",
        }
    }
}
impl std::fmt::Display for CaptureRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match self {
            Self::Identity => "the requested surface or its visibility could not be proven",
            Self::Occluded => "a possibly higher window overlaps the target",
            Self::Spanning => "the entire window must lie on one identifiable output",
            Self::Scale => "output pixels cannot be mapped exactly to the window",
            Self::Changed => "the window or display layout changed during capture",
            Self::Minimized => "the target window is minimized",
            Self::Unavailable => "the window capture provider failed",
        };
        write!(f, "{}: {reason}", self.code())
    }
}
impl std::error::Error for CaptureRefusal {}

impl CaptureRefusal {
    pub(crate) fn from_error(error: &anyhow::Error) -> Self {
        if let Some(reason) = error.downcast_ref::<Self>() {
            return *reason;
        }
        if error.is::<crate::wayland::kwin_capture::WindowMinimized>() {
            return Self::Minimized;
        }
        if crate::wayland::is_surface_identity_unproven(error) {
            return Self::Identity;
        }
        Self::Unavailable
    }
}
pub(crate) fn refusal_code(error: &anyhow::Error) -> &'static str {
    CaptureRefusal::from_error(error).code()
}

/// All window consumers enter here. A pre-resolved inventory row obtained
/// during a tree walk keeps its original owner and placement. Only the
/// verified terminal state releases pixels. There is no display transition.
pub(crate) enum WindowCapture {
    Requested { key: WindowKey, pid: Option<u32> },
    Resolved(WindowRecord),
    Verified(WindowFrame),
    Refused(CaptureRefusal, anyhow::Error),
}
impl WindowCapture {
    pub(crate) fn request(id: u64, pid: Option<u32>) -> Self {
        Self::Requested {
            key: WindowKey::current(id),
            pid,
        }
    }

    pub(crate) fn run(
        mut self,
        routes: &[WindowRoute],
        preview: Option<u32>,
    ) -> Result<WindowFrame> {
        loop {
            self = match self {
                Self::Requested { key, pid } => {
                    match inventory::resolve(key, pid).and_then(|record| {
                        record.require_exact()?;
                        Ok(record)
                    }) {
                        Ok(record) => Self::Resolved(record),
                        Err(error) => Self::Refused(CaptureRefusal::Identity, error),
                    }
                }
                Self::Resolved(record) => match WindowFrame::verify(routes, &record, preview) {
                    Ok(frame) => Self::Verified(frame),
                    Err(error) => Self::Refused(CaptureRefusal::from_error(&error), error),
                },
                Self::Verified(frame) => return Ok(frame),
                Self::Refused(reason, error) => {
                    return Err(if error.is::<CaptureRefusal>() {
                        error
                    } else {
                        error.context(reason)
                    })
                }
            };
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum WindowProof {
    ExactWindow,
    VerifiedCrop { output: String, layout: [u8; 32] },
}

/// A route can only submit a compositor window copy or an explicitly
/// verified crop. The final frame needs one more live ownership check.
#[derive(Debug)]
pub(crate) struct WindowPixels {
    pub image: CapturedImage,
    pub proof: WindowProof,
    provider: &'static str,
}

impl WindowPixels {
    pub(crate) fn exact(image: CapturedImage, provider: &'static str) -> Self {
        Self {
            image,
            provider,
            proof: WindowProof::ExactWindow,
        }
    }
    pub(crate) fn crop(
        png: Vec<u8>,
        provider: &'static str,
        output: String,
        layout: [u8; 32],
    ) -> Self {
        Self {
            image: CapturedImage::Png(png),
            provider,
            proof: WindowProof::VerifiedCrop { output, layout },
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CaptureMap {
    pub key: WindowKey,
    pub basis: Option<inventory::WindowBasis>,
    pub native: Option<NativeActionDimensions>,
    pub origin: Option<(i32, i32)>,
    pub local_size: (u32, u32),
}

pub(crate) struct WindowFrame {
    pub image: CapturedImage,
    pub map: CaptureMap,
    pub proof: WindowProof,
    provider: &'static str,
    revision: [u8; 32],
}

fn revision(value: [u8; 32]) -> String {
    use std::fmt::Write;
    value.iter().fold(String::with_capacity(64), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

impl WindowFrame {
    pub(crate) fn evidence(&self) -> CaptureEvidence {
        let scope = match self.proof {
            WindowProof::ExactWindow => "exact_window",
            WindowProof::VerifiedCrop { .. } => "verified_crop",
        };
        CaptureEvidence {
            scope: scope.into(),
            provider: self.provider.into(),
            layout_revision: Some(revision(self.revision)),
            agent_overlay: Some(
                if self.provider == "x11_drawable" {
                    "unknown"
                } else {
                    "excluded"
                }
                .into(),
            ),
        }
    }

    fn verify(routes: &[WindowRoute], target: &WindowRecord, preview: Option<u32>) -> Result<Self> {
        // An ext identifier names an exact toplevel even when the association
        // with a toolkit PID is heuristic. It grants observation only.
        let ext = target.provider == Provider::Ext;
        if !ext {
            target
                .require_exact()
                .map_err(|_| CaptureRefusal::Identity)?;
        }
        let layout = LayoutSnapshot::current()?;
        let native = if !ext && target.size.is_some() {
            Some(layout.window_dimensions(target)?)
        } else {
            None
        };
        let pixels = first_route("window capture", routes, |route| {
            route.run(target, &layout, preview)
        })?;
        let current = if ext {
            inventory::resolve(target.key, target.info.pid)
        } else {
            target.refresh()
        }
        .map_err(|_| CaptureRefusal::Identity)?;
        if target.provider != current.provider
            || current.size != target.size
            || current.placement != target.placement
            || target.content_offset != current.content_offset
        {
            return Err(CaptureRefusal::Changed.into());
        }
        if let WindowProof::VerifiedCrop {
            output,
            layout: proof,
        } = &pixels.proof
        {
            ensure!(
                !output.is_empty()
                    && *proof == layout.revision
                    && current.placement == target.placement,
                CaptureRefusal::Changed
            );
        }
        let latest = LayoutSnapshot::current().map_err(|_| CaptureRefusal::Changed)?;
        ensure!(latest.revision == layout.revision, CaptureRefusal::Changed);
        if let Some(expected) = native {
            ensure!(
                latest.window_dimensions(&current)? == expected,
                CaptureRefusal::Changed
            );
        }
        let local_size = if let Some(dim) = native {
            (dim.width(), dim.height())
        } else {
            pixels.image.dimensions()?
        };
        Ok(Self {
            image: pixels.image,
            proof: pixels.proof,
            provider: pixels.provider,
            revision: layout.revision,
            map: CaptureMap {
                key: target.key,
                basis: target.basis(),
                native,
                origin: target.placement.map(|r| (r.x, r.y)),
                local_size,
            },
        })
    }
}

pub(crate) struct DisplayFrame {
    pub png: Vec<u8>,
    pub coverage: DisplayCoverage,
    pub provider: &'static str,
    revision: Option<[u8; 32]>,
}

impl DisplayFrame {
    pub(crate) fn new(png: Vec<u8>, coverage: DisplayCoverage, provider: &'static str) -> Self {
        Self {
            png,
            coverage,
            provider,
            revision: None,
        }
    }

    pub(crate) fn read(routes: &[DisplayRoute], layout: Option<&LayoutSnapshot>) -> Result<Self> {
        let mut sample = match layout.filter(|l| l.composite) {
            Some(layout) => composite(layout)?,
            None => first_route("display capture", routes, DisplayRoute::run)?,
        };
        if let Some(layout) = layout {
            layout.verify().map_err(|_| CaptureRefusal::Changed)?;
            sample.revision = Some(layout.revision);
        }
        Ok(sample)
    }

    pub(crate) fn evidence(&self, overlay: &AgentOverlayCapture) -> CaptureEvidence {
        CaptureEvidence::display(self.provider, self.revision.map(revision), overlay)
    }
}

/// Max edge length accepted for a single SHM/XGetImage capture (px).
const MAX_CAPTURE_DIM: u32 = 16_384;
/// Max SHM segment size (1 GiB).
const MAX_CAPTURE_BYTES: usize = 1 << 30;
/// After MIT-SHM init/extension failure, same-DISPLAY may be probed again only
/// after this backoff. Request/capture failures never use this path.
const XSHM_INIT_RETRY_BACKOFF: Duration = Duration::from_secs(30);

/// Capture a window by X11 XID. Returns raw PNG bytes.
pub fn screenshot_window_bytes(xid: u64) -> Result<Vec<u8>> {
    screenshot_window_image(xid)?.into_png()
}

/// Keep native captures in memory as pixels until the caller chooses a size.
///
/// Prefers the window's redirected Composite backing pixmap when available so
/// neither this process's nor another driver's overlay (nor sibling windows)
/// can contaminate a window-only capture. Falls back to hiding our own X11
/// overlay via [`crate::overlay_capture::OverlayExcluder`] around on-screen
/// window capture when the window is not redirected.
pub(crate) fn screenshot_window_image(xid: u64) -> Result<CapturedImage> {
    if let Some(image) = capture_via_xshm_offscreen(xid) {
        return Ok(image);
    }
    let origin = crate::x11::window_info(xid).map(|w| (w.x, w.y));
    let (image, _report) = cursor_overlay::capture_exclusion::capture_excluding_overlays(
        &crate::overlay_capture::OverlayExcluder,
        |hidden| {
            let image = capture_window_with_backends(
                xid,
                capture_via_xshm,
                capture_via_persistent_xgetimage,
                capture_via_import,
            )?;
            let image = match origin {
                Some((wx, wy)) => {
                    crate::overlay_capture::scrub_captured_image_region(image, wx, wy, hidden)
                }
                None => image,
            };
            Ok::<_, anyhow::Error>((
                image,
                cursor_overlay::capture_exclusion::ResidualCheck::Clean,
            ))
        },
    )?;
    Ok(image)
}

/// Capture a window by X11 XID. Returns (base64_png, width, height).
pub fn screenshot_window(xid: u64) -> Result<(String, u32, u32)> {
    let bytes = screenshot_window_bytes(xid)?;
    let (w, h) = cua_driver_core::image_utils::png_dimensions(&bytes)?;
    Ok((BASE64.encode(&bytes), w, h))
}

/// Ordered window-capture backend cascade.
///
/// Non-empty XShm success returns immediately; otherwise try non-empty
/// XGetImage; otherwise ImageMagick. If all fail or return empty, the final
/// error preserves all three contexts. Closures are `FnOnce` only (no
/// `Send`/`Sync` bounds) so unit tests can drive them with `Rc`/`Cell`.
fn capture_window_with_backends(
    xid: u64,
    xshm: impl FnOnce(u64) -> Result<CapturedImage>,
    xgetimage: impl FnOnce(u64) -> Result<CapturedImage>,
    imagemagick: impl FnOnce(u64) -> Result<Vec<u8>>,
) -> Result<CapturedImage> {
    let xshm_err = match xshm(xid) {
        Ok(bytes) if !bytes.is_empty() => return Ok(bytes),
        Ok(_) => "XShm returned empty image".to_string(),
        Err(e) => format!("{e:#}"),
    };

    let xgetimage_err = match xgetimage(xid) {
        Ok(bytes) if !bytes.is_empty() => return Ok(bytes),
        Ok(_) => "XGetImage returned empty image".to_string(),
        Err(e) => format!("{e:#}"),
    };

    let imagemagick_err = match imagemagick(xid) {
        Ok(bytes) if !bytes.is_empty() => return Ok(CapturedImage::Png(bytes)),
        Ok(_) => "ImageMagick returned empty image".to_string(),
        Err(e) => format!("{e:#}"),
    };

    Err(anyhow!(
        "all Linux window capture backends failed\n- XShm: {xshm_err}\n- XGetImage: {xgetimage_err}\n- ImageMagick: {imagemagick_err}"
    ))
}

/// Longest an `import` run may take before it is killed.
///
/// Given a window id the server no longer knows, ImageMagick falls back to
/// its interactive `XSelectWindow`: it grabs the X server and waits for a
/// mouse click that never comes, and every other X client on the display
/// hangs with it until the process dies. Killing it releases the grab.
const IMPORT_TIMEOUT: Duration = Duration::from_secs(5);

fn capture_via_import(xid: u64) -> Result<Vec<u8>> {
    if !crate::x11::window_exists(xid) {
        bail!("window {xid} no longer exists");
    }
    let child = Command::new("import")
        .args(["-window", &xid.to_string(), "png:-"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| anyhow!("failed to launch ImageMagick import: {e}"))?;
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let out = match rx.recv_timeout(IMPORT_TIMEOUT) {
        Ok(out) => out.map_err(|e| anyhow!("failed to wait for ImageMagick import: {e}"))?,
        Err(_) => {
            // SAFETY: plain libc call on a pid this process spawned and has not reaped.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            bail!("ImageMagick import did not exit within {IMPORT_TIMEOUT:?} and was killed");
        }
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = stderr.trim().chars().take(512).collect::<String>();
        bail!("ImageMagick import exited {}: {detail}", out.status);
    }
    if out.stdout.is_empty() {
        bail!("ImageMagick import returned empty stdout");
    }
    Ok(out.stdout)
}

// ── shared pixel conversion ───────────────────────────────────────────────

#[derive(Clone)]
struct PixelCatalog {
    image_byte_order: ImageOrder,
    formats: Vec<Format>,
    visuals: Vec<Visualtype>,
}

#[derive(Clone, Copy)]
struct PackedLayout {
    byte_order: ImageOrder,
    bytes_per_pixel: usize,
    stride: usize,
    len: usize,
}

#[derive(Clone)]
struct PixelDecoder {
    layout: PackedLayout,
    red_mask: u32,
    green_mask: u32,
    blue_mask: u32,
    direct_colors: Option<Vec<[u8; 3]>>,
}

impl PixelCatalog {
    fn from_setup(setup: &Setup) -> Self {
        Self {
            image_byte_order: setup.image_byte_order,
            formats: setup.pixmap_formats.clone(),
            visuals: setup
                .roots
                .iter()
                .flat_map(|screen| screen.allowed_depths.iter())
                .flat_map(|depth| depth.visuals.iter().copied())
                .collect(),
        }
    }

    fn packed_layout(&self, w: u32, h: u32, depth: u8) -> Result<PackedLayout> {
        checked_capture_dimensions(w, h)?;
        let format = self
            .formats
            .iter()
            .find(|format| format.depth == depth)
            .ok_or_else(|| anyhow!("no X11 pixmap format for depth {depth}"))?;
        if !matches!(format.bits_per_pixel, 16 | 24 | 32) {
            bail!(
                "unsupported X11 bits-per-pixel {} for depth {depth}",
                format.bits_per_pixel
            );
        }
        if !matches!(format.scanline_pad, 8 | 16 | 32) {
            bail!(
                "unsupported X11 scanline pad {} for depth {depth}",
                format.scanline_pad
            );
        }

        let row_bits = u64::from(w)
            .checked_mul(u64::from(format.bits_per_pixel))
            .ok_or_else(|| anyhow!("window geometry {w}x{h} overflows row length"))?;
        let pad = u64::from(format.scanline_pad);
        let stride_bits = row_bits
            .checked_add(pad - 1)
            .map(|bits| (bits / pad) * pad)
            .ok_or_else(|| anyhow!("window geometry {w}x{h} overflows padded row length"))?;
        let stride = usize::try_from(stride_bits / 8)
            .map_err(|_| anyhow!("window geometry {w}x{h} stride does not fit usize"))?;
        let len = stride
            .checked_mul(h as usize)
            .ok_or_else(|| anyhow!("window geometry {w}x{h} overflows byte length"))?;
        if len == 0 || len > MAX_CAPTURE_BYTES {
            bail!("window capture size {len} out of bounds (max {MAX_CAPTURE_BYTES})");
        }
        Ok(PackedLayout {
            byte_order: self.image_byte_order,
            bytes_per_pixel: usize::from(format.bits_per_pixel / 8),
            stride,
            len,
        })
    }

    fn decoder(
        &self,
        w: u32,
        h: u32,
        depth: u8,
        visual_id: u32,
        query_colormap: impl FnOnce(&Visualtype) -> Result<Vec<[u8; 3]>>,
    ) -> Result<PixelDecoder> {
        let layout = self.packed_layout(w, h, depth)?;
        let visual = self
            .visuals
            .iter()
            .find(|visual| visual.visual_id == visual_id)
            .ok_or_else(|| anyhow!("unknown X11 visual 0x{visual_id:x} for depth {depth}"))?;
        if !matches!(
            visual.class,
            VisualClass::TRUE_COLOR | VisualClass::DIRECT_COLOR
        ) {
            bail!(
                "unsupported X11 visual class {:?} for visual 0x{visual_id:x}",
                visual.class
            );
        }
        for (name, mask) in [
            ("red", visual.red_mask),
            ("green", visual.green_mask),
            ("blue", visual.blue_mask),
        ] {
            validate_component_mask(name, mask)?;
        }
        if visual.red_mask & visual.green_mask != 0
            || visual.red_mask & visual.blue_mask != 0
            || visual.green_mask & visual.blue_mask != 0
        {
            bail!("overlapping RGB masks for X11 visual 0x{visual_id:x}");
        }
        let direct_colors = if visual.class == VisualClass::DIRECT_COLOR {
            Some(query_colormap(visual)?)
        } else {
            None
        };
        Ok(PixelDecoder {
            layout,
            red_mask: visual.red_mask,
            green_mask: visual.green_mask,
            blue_mask: visual.blue_mask,
            direct_colors,
        })
    }
}

/// DirectColor masks address separate color ramps, not RGB intensities. Fetch
/// them from the window on every frame: applications can replace the colormap
/// or change its entries without changing the pixels or the visual.
fn query_direct_colors(
    conn: &x11rb::rust_connection::RustConnection,
    window: u32,
    visual: &Visualtype,
) -> Result<Vec<[u8; 3]>> {
    use x11rb::protocol::xproto::ConnectionExt as _;

    let masks = [visual.red_mask, visual.green_mask, visual.blue_mask];
    let entries = masks
        .iter()
        .map(|mask| (mask >> mask.trailing_zeros()) + 1)
        .max()
        .unwrap_or(0);
    if entries == 0 || entries > u32::from(visual.colormap_entries) {
        bail!("DirectColor masks exceed the visual's colormap entries");
    }
    let attributes = conn.get_window_attributes(window)?.reply()?;
    if attributes.visual != visual.visual_id {
        bail!("X11 capture visual differs from window visual");
    }
    let mut colors = Vec::with_capacity(entries as usize);
    // Fit ordinary X11 request limits even for 16-bit component maps.
    for start in (0..entries).step_by(1024) {
        let pixels: Vec<_> = (start..entries.min(start + 1024))
            .map(|index| {
                masks.iter().fold(0, |pixel, mask| {
                    pixel | ((index << mask.trailing_zeros()) & mask)
                })
            })
            .collect();
        let reply = conn.query_colors(attributes.colormap, &pixels)?.reply()?;
        if reply.colors.len() != pixels.len() {
            bail!("X11 QueryColors returned an incomplete DirectColor map");
        }
        colors.extend(reply.colors.iter().map(|color| {
            [color.red, color.green, color.blue].map(|value| ((u32::from(value) + 128) / 257) as u8)
        }));
    }
    Ok(colors)
}

fn checked_capture_dimensions(w: u32, h: u32) -> Result<()> {
    if w == 0 || h == 0 {
        bail!("window geometry is 0x0");
    }
    if w > MAX_CAPTURE_DIM || h > MAX_CAPTURE_DIM {
        bail!("window geometry {w}x{h} exceeds max {MAX_CAPTURE_DIM}px edge");
    }
    Ok(())
}

fn validate_component_mask(name: &str, mask: u32) -> Result<()> {
    if mask == 0 {
        bail!("X11 {name} mask is zero");
    }
    let normalized = mask >> mask.trailing_zeros();
    if normalized & normalized.wrapping_add(1) != 0 {
        bail!("X11 {name} mask 0x{mask:x} is not contiguous");
    }
    Ok(())
}

fn component_to_u8(pixel: u32, mask: u32) -> u8 {
    let shifted_mask = mask >> mask.trailing_zeros();
    let value = (pixel & mask) >> mask.trailing_zeros();
    ((u64::from(value) * 255 + u64::from(shifted_mask) / 2) / u64::from(shifted_mask)) as u8
}

/// Decode a ZPixmap to RGBA. With `alpha`, the pixel bits outside the RGB
/// masks are the alpha channel, as in a depth-32 ARGB visual; otherwise every
/// pixel is opaque.
fn packed_zpixmap_to_rgba(
    data: &[u8],
    w: u32,
    h: u32,
    decoder: &PixelDecoder,
    alpha: bool,
) -> Result<Vec<u8>> {
    if data.len() != decoder.layout.len {
        bail!(
            "pixel buffer length {} != expected {} ({}x{})",
            data.len(),
            decoder.layout.len,
            w,
            h
        );
    }
    let rgba_len = (w as usize)
        .checked_mul(h as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| anyhow!("window geometry {w}x{h} overflows RGBA length"))?;
    let alpha_mask = if alpha {
        let bits = decoder.layout.bytes_per_pixel * 8;
        let pixel_mask = if bits >= 32 {
            u32::MAX
        } else {
            (1u32 << bits) - 1
        };
        let mask = pixel_mask & !(decoder.red_mask | decoder.green_mask | decoder.blue_mask);
        (mask != 0).then_some(mask)
    } else {
        None
    };
    let mut rgba = Vec::with_capacity(rgba_len);
    for y in 0..h as usize {
        let row = &data[y * decoder.layout.stride..(y + 1) * decoder.layout.stride];
        for x in 0..w as usize {
            let start = x * decoder.layout.bytes_per_pixel;
            let bytes = &row[start..start + decoder.layout.bytes_per_pixel];
            let pixel = if decoder.layout.byte_order == ImageOrder::LSB_FIRST {
                bytes.iter().enumerate().fold(0u32, |value, (index, byte)| {
                    value | (u32::from(*byte) << (index * 8))
                })
            } else if decoder.layout.byte_order == ImageOrder::MSB_FIRST {
                bytes
                    .iter()
                    .fold(0u32, |value, byte| (value << 8) | u32::from(*byte))
            } else {
                bail!("unsupported X11 image byte order");
            };
            let masks = [decoder.red_mask, decoder.green_mask, decoder.blue_mask];
            for (channel, mask) in masks.into_iter().enumerate() {
                let value = match &decoder.direct_colors {
                    Some(colors) => {
                        colors[((pixel & mask) >> mask.trailing_zeros()) as usize][channel]
                    }
                    None => component_to_u8(pixel, mask),
                };
                rgba.push(value);
            }
            rgba.push(alpha_mask.map_or(255, |mask| component_to_u8(pixel, mask)));
        }
    }
    Ok(rgba)
}

fn xid_to_window(xid: u64) -> Result<u32> {
    u32::try_from(xid).map_err(|_| anyhow!("X11 window id {xid} does not fit u32"))
}

fn current_display() -> String {
    std::env::var("DISPLAY").unwrap_or_default()
}

fn lock_mutex<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ── persistent MIT-SHM session ────────────────────────────────────────────

struct ShmBuffer {
    seg: u32,
    map: memmap2::MmapMut,
    capacity: usize,
}

struct XShmSession {
    display: String,
    conn: x11rb::rust_connection::RustConnection,
    pixels: PixelCatalog,
    #[allow(dead_code)]
    screen_num: usize,
    /// True when the X server advertises Composite >= 0.2 (`NameWindowPixmap`).
    composite: bool,
    buffer: Option<ShmBuffer>,
}

enum XShmState {
    /// No live session yet (or after a full reset).
    Uninit,
    /// MIT-SHM init/extension unavailable for `display` until `retry_after`.
    /// Do not reprob each frame while the backoff is active. Request/capture
    /// failures must never land here — they reset to `Uninit` instead.
    Unsupported {
        display: String,
        reason: String,
        retry_after: Instant,
    },
    // Boxed: a live session is ~0.6 KiB and the other states are small.
    Ready(Box<XShmSession>),
}

impl XShmState {
    /// Build `Unsupported` from an initialization/extension failure.
    /// `now` is injected so pure policy tests need not sleep.
    fn unsupported_after_init_failure(display: String, reason: String, now: Instant) -> Self {
        Self::Unsupported {
            display,
            reason,
            retry_after: now + XSHM_INIT_RETRY_BACKOFF,
        }
    }

    /// State after a failed capture request even after reconnect+retry.
    /// Never caches as `Unsupported` — stale windows and transport blips must
    /// remain recoverable on the next call.
    fn after_capture_retry_failure() -> Self {
        Self::Uninit
    }

    /// Consume init backoff for `display` at caller-supplied `now`.
    ///
    /// - Same-DISPLAY `Unsupported` before `retry_after`: leave state, `Err(reason)`.
    /// - Same-DISPLAY `Unsupported` at/after deadline: reset to `Uninit`, `Ok(())`.
    /// - Different-DISPLAY `Unsupported`: reset to `Uninit`, `Ok(())`.
    /// - `Ready` / `Uninit`: leave state, `Ok(())`.
    fn consume_init_backoff(
        &mut self,
        display: &str,
        now: Instant,
    ) -> std::result::Result<(), String> {
        match self {
            Self::Unsupported {
                display: d,
                reason,
                retry_after,
            } if d.as_str() == display => {
                if now < *retry_after {
                    Err(reason.clone())
                } else {
                    *self = Self::Uninit;
                    Ok(())
                }
            }
            Self::Unsupported { .. } => {
                *self = Self::Uninit;
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

impl Drop for XShmSession {
    fn drop(&mut self) {
        self.detach_buffer_best_effort();
    }
}

/// Run `map` after a server SHM segment has been created. On map error,
/// invoke `cleanup` exactly once (best-effort detach) and return the
/// original map error unchanged. Success path never calls cleanup.
fn map_created_segment_with_cleanup<T>(
    map: impl FnOnce() -> Result<T>,
    cleanup: impl FnOnce(),
) -> Result<T> {
    match map() {
        Ok(v) => Ok(v),
        Err(e) => {
            cleanup();
            Err(e)
        }
    }
}

impl XShmSession {
    fn connect(display: String) -> Result<Self> {
        use x11rb::protocol::shm::ConnectionExt as _;

        let (conn, screen_num) = x11rb::rust_connection::RustConnection::connect(Some(&display))
            .map_err(|e| anyhow!("X11 connect for SHM: {e}"))?;
        let pixels = PixelCatalog::from_setup(conn.setup());

        // MUST query version before any other SHM request.
        let ver = conn
            .shm_query_version()
            .map_err(|e| anyhow!("shm_query_version request: {e}"))?
            .reply()
            .map_err(|e| anyhow!("shm_query_version reply: {e}"))?;

        // CreateSegment requires MIT-SHM >= 1.2.
        if ver.major_version < 1 || (ver.major_version == 1 && ver.minor_version < 2) {
            bail!(
                "MIT-SHM {}.{} < 1.2 (CreateSegment unsupported)",
                ver.major_version,
                ver.minor_version
            );
        }

        // Probe Composite >= 0.2 once per session so redirected windows can be
        // read from their offscreen backing pixmap without overlay contamination.
        let composite = {
            use x11rb::protocol::composite::ConnectionExt as _;
            conn.composite_query_version(0, 4)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .is_some_and(|v| v.major_version > 0 || v.minor_version >= 2)
        };

        Ok(Self {
            display,
            conn,
            pixels,
            screen_num,
            composite,
            buffer: None,
        })
    }

    fn detach_buffer_best_effort(&mut self) {
        let _ = self.detach_buffer();
    }

    fn detach_buffer(&mut self) -> Result<()> {
        use x11rb::protocol::shm::ConnectionExt as _;
        if let Some(buf) = self.buffer.take() {
            let seg = buf.seg;
            let detach = self
                .conn
                .shm_detach(seg)
                .map_err(|e| anyhow!("shm_detach request for segment 0x{seg:x}: {e}"))?
                .check()
                .map_err(|e| anyhow!("shm_detach reply for segment 0x{seg:x}: {e}"));
            // Drop the mapping even when the connection is already broken.
            drop(buf);
            detach?;
        }
        Ok(())
    }

    fn ensure_buffer(&mut self, need: usize) -> Result<()> {
        use x11rb::connection::Connection;
        use x11rb::protocol::shm::ConnectionExt as _;

        if need == 0 {
            bail!("SHM buffer size must be nonzero");
        }
        if need > MAX_CAPTURE_BYTES {
            bail!("SHM buffer size {need} exceeds max {MAX_CAPTURE_BYTES}");
        }
        if let Some(buf) = &self.buffer {
            if buf.capacity >= need {
                return Ok(());
            }
        }

        // Grow: detach old segment and drop old mapping before allocating.
        self.detach_buffer()?;

        let size_u32 =
            u32::try_from(need).map_err(|_| anyhow!("SHM buffer size {need} does not fit u32"))?;
        let seg = self
            .conn
            .generate_id()
            .map_err(|e| anyhow!("generate_id for SHM segment: {e}"))?;
        let reply = self
            .conn
            .shm_create_segment(seg, size_u32, false)
            .map_err(|e| anyhow!("shm_create_segment request: {e}"))?
            .reply()
            .map_err(|e| anyhow!("shm_create_segment reply: {e}"))?;

        let fd = reply.shm_fd;
        // SAFETY: we own the server-returned FD for a segment of exactly
        // `need` bytes (fixed nonzero size from CreateSegment). We never
        // truncate the underlying object while the mapping is live.
        // On map failure, detach the just-created server segment before
        // returning so it is not leaked until connection teardown.
        let map = map_created_segment_with_cleanup(
            || unsafe {
                memmap2::MmapOptions::new()
                    .len(need)
                    .map_mut(&fd)
                    .map_err(|e| anyhow!("mmap MIT-SHM CreateSegment FD: {e}"))
            },
            || {
                if let Ok(cookie) = self.conn.shm_detach(seg) {
                    let _ = cookie.check();
                }
            },
        )?;
        // Mapping retains the pages; FD can close.
        drop(fd);

        self.buffer = Some(ShmBuffer {
            seg,
            map,
            capacity: need,
        });
        Ok(())
    }

    /// Try reading a redirected window's clean offscreen backing pixmap via
    /// `CompositeNameWindowPixmap`. Returns `Ok(None)` without failing the
    /// session when Composite is unavailable or the window is not redirected.
    fn capture_raw_offscreen(&mut self, xid: u64) -> Result<Option<RawFrame>> {
        use x11rb::connection::Connection as _;
        use x11rb::protocol::composite::ConnectionExt as _;
        use x11rb::protocol::shm::ConnectionExt as _;
        use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat};

        if !self.composite {
            return Ok(None);
        }
        let window = xid_to_window(xid)?;
        let Some(geom) = self
            .conn
            .get_geometry(window)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return Ok(None);
        };
        let Some(attrs) = self
            .conn
            .get_window_attributes(window)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return Ok(None);
        };
        if attrs.visual == 0 {
            return Ok(None);
        }

        let w = u32::from(geom.width);
        let h = u32::from(geom.height);
        let layout = self.pixels.packed_layout(w, h, geom.depth)?;
        let need = layout.len;

        let Ok(pixmap) = self.conn.generate_id() else {
            return Ok(None);
        };
        if self
            .conn
            .composite_name_window_pixmap(window, pixmap)
            .ok()
            .and_then(|c| c.check().ok())
            .is_none()
        {
            return Ok(None);
        }

        let read_result = (|| -> Result<Option<RawFrame>> {
            let Some(pgeom) = self
                .conn
                .get_geometry(pixmap)
                .ok()
                .and_then(|c| c.reply().ok())
            else {
                return Ok(None);
            };
            let border = geom.border_width;
            let req_w = geom.width.saturating_add(border.saturating_mul(2));
            let req_h = geom.height.saturating_add(border.saturating_mul(2));
            if pgeom.depth != geom.depth || pgeom.width < req_w || pgeom.height < req_h {
                return Ok(None);
            }

            self.ensure_buffer(need)?;
            let (seg, map_len) = {
                let buf = self
                    .buffer
                    .as_ref()
                    .ok_or_else(|| anyhow!("SHM buffer missing after ensure"))?;
                if buf.map.len() < need {
                    bail!("mapped SHM length {} < required {need}", buf.map.len());
                }
                (buf.seg, buf.map.len())
            };

            let reply = match self
                .conn
                .shm_get_image(
                    pixmap,
                    border as i16,
                    border as i16,
                    geom.width,
                    geom.height,
                    !0u32,
                    u8::from(ImageFormat::Z_PIXMAP),
                    seg,
                    0,
                )
                .ok()
                .and_then(|c| c.reply().ok())
            {
                Some(r) => r,
                None => return Ok(None),
            };

            match reply.depth {
                16 | 24 | 32 => {}
                _ => return Ok(None),
            }
            let size = reply.size as usize;
            if size != need || size > map_len {
                return Ok(None);
            }
            let data = {
                let buf = self
                    .buffer
                    .as_ref()
                    .ok_or_else(|| anyhow!("SHM buffer missing after get_image"))?;
                buf.map[..size].to_vec()
            };
            // `ShmGetImage` on a Pixmap always returns `visual == 0`; use the
            // owning window's visual from `GetWindowAttributes`.
            let visual = if reply.visual != 0 {
                reply.visual
            } else {
                attrs.visual
            };
            Ok(Some(RawFrame {
                data,
                w,
                h,
                decoder: self.pixels.decoder(w, h, reply.depth, visual, |vis| {
                    query_direct_colors(&self.conn, window, vis)
                })?,
            }))
        })();

        let _ = self.conn.free_pixmap(pixmap);
        let _ = self.conn.flush();
        read_result
    }

    /// Geometry + SHM request/reply + copy into owned Vec. Caller encodes off-lock.
    fn capture_raw(&mut self, xid: u64) -> Result<RawFrame> {
        use x11rb::protocol::shm::ConnectionExt as _;
        use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat};

        let window = xid_to_window(xid)?;
        let geom = self
            .conn
            .get_geometry(window)
            .map_err(|e| anyhow!("get_geometry request: {e}"))?
            .reply()
            .map_err(|e| anyhow!("get_geometry reply: {e}"))?;
        let w = u32::from(geom.width);
        let h = u32::from(geom.height);
        let layout = self.pixels.packed_layout(w, h, geom.depth)?;
        let need = layout.len;

        self.ensure_buffer(need)?;
        let (seg, map_len) = {
            let buf = self
                .buffer
                .as_ref()
                .ok_or_else(|| anyhow!("SHM buffer missing after ensure"))?;
            if buf.map.len() < need {
                bail!("mapped SHM length {} < required {need}", buf.map.len());
            }
            (buf.seg, buf.map.len())
        };

        let reply = self
            .conn
            .shm_get_image(
                window,
                0,
                0,
                geom.width,
                geom.height,
                !0u32,
                u8::from(ImageFormat::Z_PIXMAP),
                seg,
                0,
            )
            .map_err(|e| anyhow!("shm_get_image request: {e}"))?
            .reply()
            .map_err(|e| anyhow!("shm_get_image reply: {e}"))?;

        match reply.depth {
            16 | 24 | 32 => {}
            other => bail!("Unsupported depth: {other}"),
        }

        let size = reply.size as usize;
        if size != need {
            bail!(
                "shm_get_image size {size} != expected {need} ({}x{}, depth {}, stride {})",
                w,
                h,
                reply.depth,
                layout.stride
            );
        }
        if size > map_len {
            bail!("shm_get_image size {size} exceeds mapped {map_len}");
        }

        let data = {
            let buf = self
                .buffer
                .as_ref()
                .ok_or_else(|| anyhow!("SHM buffer missing after get_image"))?;
            buf.map[..size].to_vec()
        };
        Ok(RawFrame {
            data,
            w,
            h,
            decoder: self
                .pixels
                .decoder(w, h, reply.depth, reply.visual, |visual| {
                    query_direct_colors(&self.conn, window, visual)
                })?,
        })
    }
}

struct RawFrame {
    data: Vec<u8>,
    w: u32,
    h: u32,
    decoder: PixelDecoder,
}

impl RawFrame {
    fn into_image(self) -> Result<CapturedImage> {
        let Self {
            mut data,
            w,
            h,
            decoder,
        } = self;
        let layout = decoder.layout;
        // On the common TrueColor BGRX layout the owned transfer buffer
        // already has the right stride. X's padding byte is not alpha.
        let rgba = if decoder.direct_colors.is_none()
            && (decoder.red_mask, decoder.green_mask, decoder.blue_mask) == (0xff0000, 0xff00, 0xff)
            && layout.byte_order == ImageOrder::LSB_FIRST
            && layout.bytes_per_pixel == 4
            && layout.stride == w as usize * 4
            && layout.len == data.len()
            && data.len() == layout.stride * h as usize
        {
            for pixel in data.chunks_exact_mut(4) {
                pixel.swap(0, 2);
                pixel[3] = 255;
            }
            data
        } else {
            packed_zpixmap_to_rgba(&data, w, h, &decoder, false)?
        };
        Ok(CapturedImage::Rgba(RgbaFrame {
            width: w,
            height: h,
            rgba,
        }))
    }
}

fn xshm_state() -> &'static Mutex<XShmState> {
    static STATE: OnceLock<Mutex<XShmState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(XShmState::Uninit))
}

fn capture_via_xshm_offscreen(xid: u64) -> Option<CapturedImage> {
    let display = current_display();
    let mut guard = lock_mutex(xshm_state());
    if guard
        .consume_init_backoff(&display, Instant::now())
        .is_err()
    {
        return None;
    }
    if ensure_xshm_ready(&mut guard, &display).is_err() {
        return None;
    }
    let frame = match &mut *guard {
        XShmState::Ready(session) => session.capture_raw_offscreen(xid).ok().flatten()?,
        _ => return None,
    };
    drop(guard);
    frame.into_image().ok()
}

fn capture_via_xshm(xid: u64) -> Result<CapturedImage> {
    let display = current_display();
    let mut guard = lock_mutex(xshm_state());
    let frame = capture_raw_via_xshm_state(&mut guard, &display, xid)?;

    // Release the session mutex before pixel conversion.
    drop(guard);
    frame.into_image()
}

fn capture_raw_via_xshm_state(guard: &mut XShmState, display: &str, xid: u64) -> Result<RawFrame> {
    // Init backoff for this DISPLAY — no per-frame reprobe while active.
    // Expired same-DISPLAY / different-DISPLAY Unsupported → Uninit (probeable).
    if let Err(reason) = guard.consume_init_backoff(display, Instant::now()) {
        bail!("MIT-SHM disabled for DISPLAY={display}: {reason}");
    }

    // Ensure Ready session for current DISPLAY (connect only on init/recovery).
    match ensure_xshm_ready(guard, display) {
        Ok(()) => {}
        Err(e) => {
            let reason = format!("{e:#}");
            *guard = XShmState::unsupported_after_init_failure(
                display.to_string(),
                reason.clone(),
                Instant::now(),
            );
            bail!("MIT-SHM init failed for DISPLAY={display}: {reason}");
        }
    }

    // Warm capture under lock (geometry + SHM + copy only).
    let first = {
        let session = match &mut *guard {
            XShmState::Ready(session) => session,
            _ => bail!("internal: XShm state not Ready after ensure"),
        };
        session.capture_raw(xid)
    };

    match first {
        Ok(frame) => Ok(frame),
        Err(first_err) => {
            // Cached session failure: discard/detach and reconnect+retry once.
            *guard = XShmState::Uninit;
            let retry_init = ensure_xshm_ready(guard, display);
            let second = match retry_init {
                Ok(()) => {
                    let session = match &mut *guard {
                        XShmState::Ready(session) => session,
                        _ => {
                            return Err(anyhow!("internal: XShm not Ready after reconnect"));
                        }
                    };
                    session.capture_raw(xid)
                }
                Err(e) => Err(e),
            };
            match second {
                Ok(frame) => Ok(frame),
                Err(second_err) => {
                    let combined = format!("first: {first_err:#}; retry: {second_err:#}");
                    // Request/capture failures never enter Unsupported.
                    *guard = XShmState::after_capture_retry_failure();
                    bail!(
                        "MIT-SHM capture failed after reconnect for DISPLAY={display}: {combined}"
                    );
                }
            }
        }
    }
}

fn ensure_xshm_ready(guard: &mut XShmState, display: &str) -> Result<()> {
    match guard {
        XShmState::Ready(session) if session.display == display => Ok(()),
        XShmState::Unsupported {
            display: d, reason, ..
        } if d == display => {
            // Defensive: call sites should consume backoff first.
            bail!("MIT-SHM disabled for DISPLAY={display}: {reason}");
        }
        _ => {
            // DISPLAY change or Uninit: drop old session (Detach on Drop) and reconnect.
            *guard = XShmState::Uninit;
            let session = XShmSession::connect(display.to_string())?;
            *guard = XShmState::Ready(Box::new(session));
            Ok(())
        }
    }
}

// ── persistent plain XGetImage session ────────────────────────────────────

struct XGetImageSession {
    display: String,
    conn: x11rb::rust_connection::RustConnection,
    pixels: PixelCatalog,
}

fn xgetimage_state() -> &'static Mutex<Option<XGetImageSession>> {
    static STATE: OnceLock<Mutex<Option<XGetImageSession>>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(None))
}

fn capture_via_persistent_xgetimage(xid: u64) -> Result<CapturedImage> {
    let display = current_display();
    let mut guard = lock_mutex(xgetimage_state());

    ensure_xgetimage_ready(&mut guard, &display)
        .map_err(|e| anyhow!("XGetImage connect: {e:#}"))?;

    let first = match guard.as_mut() {
        Some(session) => session.capture_raw(xid),
        None => Err(anyhow!("internal: XGetImage session missing after ensure")),
    };

    let frame = match first {
        Ok(frame) => frame,
        Err(first_err) => {
            // Cached connection failure → reconnect once.
            *guard = None;
            ensure_xgetimage_ready(&mut guard, &display)
                .map_err(|e| anyhow!("XGetImage reconnect after error ({first_err:#}): {e:#}"))?;
            match guard.as_mut() {
                Some(session) => session.capture_raw(xid).map_err(|e| {
                    anyhow!("XGetImage failed after reconnect (first: {first_err:#}): {e:#}")
                })?,
                None => {
                    bail!("XGetImage session missing after reconnect (first: {first_err:#})")
                }
            }
        }
    };

    drop(guard);
    frame.into_image()
}

fn ensure_xgetimage_ready(guard: &mut Option<XGetImageSession>, display: &str) -> Result<()> {
    if let Some(session) = guard.as_ref() {
        if session.display == display {
            return Ok(());
        }
    }
    *guard = None;
    *guard = Some(XGetImageSession::connect(display.to_string())?);
    Ok(())
}

impl XGetImageSession {
    fn connect(display: String) -> Result<Self> {
        let (conn, _screen) = x11rb::rust_connection::RustConnection::connect(Some(&display))
            .map_err(|e| anyhow!("{e}"))?;
        let pixels = PixelCatalog::from_setup(conn.setup());
        Ok(Self {
            display,
            conn,
            pixels,
        })
    }

    fn capture_raw(&mut self, xid: u64) -> Result<RawFrame> {
        use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat};

        let window = xid_to_window(xid)?;
        let geom = self
            .conn
            .get_geometry(window)
            .map_err(|e| anyhow!("get_geometry request: {e}"))?
            .reply()
            .map_err(|e| anyhow!("get_geometry reply: {e}"))?;
        let w = u32::from(geom.width);
        let h = u32::from(geom.height);
        let layout = self.pixels.packed_layout(w, h, geom.depth)?;
        let need = layout.len;

        let img = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                window,
                0,
                0,
                geom.width,
                geom.height,
                !0u32,
            )
            .map_err(|e| anyhow!("get_image request: {e}"))?
            .reply()
            .map_err(|e| anyhow!("get_image reply: {e}"))?;

        match img.depth {
            16 | 24 | 32 => {}
            other => bail!("Unsupported depth: {other}"),
        }
        if img.data.len() != need {
            bail!(
                "XGetImage data length {} != expected {need} ({}x{})",
                img.data.len(),
                w,
                h
            );
        }

        Ok(RawFrame {
            data: img.data,
            w,
            h,
            decoder: self.pixels.decoder(w, h, img.depth, img.visual, |visual| {
                query_direct_colors(&self.conn, window, visual)
            })?,
        })
    }
}

/// Public version of png_dimensions for use in tool code.
pub fn png_dimensions_pub(data: &[u8]) -> Result<(u32, u32)> {
    cua_driver_core::image_utils::png_dimensions(data)
}

// NOTE: the previously-inline `png_dimensions`, `write_uncompressed_png`,
// `write_png_chunk`, `zlib_store`, `adler32` (and `crc32_ieee` below)
// were extracted to `cua_driver_core::image_utils` in the 2026-05 dedup
// audit so all three platforms call the same code. See
// `CUA_DRIVER_RS_DEDUP_AUDIT.md`. RGBA-encoding callers below now go
// through `cua_driver_core::image_utils::encode_rgba_to_png`.

/// Composite only named outputs from this layout. A missing output
/// invalidates the frame instead of stretching the first monitor across it.
fn composite(layout: &crate::layout::LayoutSnapshot) -> Result<DisplayFrame> {
    use crate::layout::Provider;
    let frame = &layout.frame;
    let (png, provider) = match layout.provider {
        Provider::Hyprland => (
            crate::wayland::hyprland::compose_desktop_capture(frame)?,
            "hyprland_grim",
        ),
        Provider::Niri => (
            crate::wayland::niri::compose_desktop_capture(frame)?,
            "niri_screencopy",
        ),
        Provider::Umbriel => (
            crate::wayland::umbriel_ipc::compose_desktop_capture(frame)?,
            "umbriel_screencopy",
        ),
        Provider::XdgOutput | Provider::WlOutput => {
            let canvas = crate::wayland::hyprland::compose_frame(frame, |rect| {
                let output = layout
                    .outputs
                    .iter()
                    .find(|o| o.rect == *rect && o.powered)
                    .ok_or(CaptureRefusal::Changed)?;
                let size = crop::output_size(output)?;
                let png = crate::wayland::named_output(&rect.name, output.transform)?;
                anyhow::ensure!(png_dimensions_pub(&png)? == size, CaptureRefusal::Scale);
                Ok(
                    image::load_from_memory_with_format(&png, image::ImageFormat::Png)?
                        .into_rgba8(),
                )
            })?;
            (
                cua_driver_core::image_utils::encode_rgba_to_png(
                    canvas.as_raw(),
                    canvas.width(),
                    canvas.height(),
                )?,
                "wlr_screencopy",
            )
        }
        _ => bail!("capture_unavailable: no named output route for this layout"),
    };
    Ok(DisplayFrame::new(png, DisplayCoverage::Screen, provider))
}

/// Unbound callers can still take an explicit desktop screenshot.
pub fn screenshot_display_bytes() -> Result<Vec<u8>> {
    Ok(screenshot_display_bytes_with_coverage()?.0)
}

/// How much of the screen a desktop capture shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DisplayCoverage {
    /// What the screen shows.
    #[default]
    Screen,
    /// The X11 top-level windows only: the X server refused to read its root
    /// window (rootless Xwayland), and no compositor route captured the
    /// screen, as on WSLg's Weston. Native Wayland windows are missing.
    X11WindowsOnly,
}

impl DisplayCoverage {
    /// The `capture_coverage` value a tool reports for a partial capture.
    pub fn wire_name(self) -> &'static str {
        match self {
            Self::Screen => "screen",
            Self::X11WindowsOnly => "x11_windows_only",
        }
    }
}

/// An explicit desktop observation. Layout-free consumers (e.g. portal
/// diagnosis) do not publish an action binding.
pub fn screenshot_display_bytes_with_coverage() -> Result<(Vec<u8>, DisplayCoverage)> {
    let layout = if crate::session::is_wayland() {
        crate::layout::LayoutSnapshot::current().ok()
    } else {
        None
    };
    let frame = crate::routes::routes().capture_display(layout.as_ref())?;
    Ok((frame.png, frame.coverage))
}

/// An X11 root capture or an explicitly partial XWayland composition.
pub(crate) fn screenshot_display_bytes_x11() -> Result<DisplayFrame> {
    // Try `import -window root png:-` (ImageMagick).
    let out = Command::new("import")
        .args(["-window", "root", "png:-"])
        .output();
    if let Ok(o) = out {
        if o.status.success() && !o.stdout.is_empty() {
            return Ok(DisplayFrame::new(
                o.stdout,
                DisplayCoverage::Screen,
                "x11_import",
            ));
        }
    }
    // Fallback: x11rb XGetImage on the root window.
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::*;
    use x11rb::rust_connection::RustConnection;
    let (conn, screen_num) = RustConnection::connect(None)
        .map_err(|e| anyhow::anyhow!("{e}{}", crate::no_display_hint()))?;
    let root = conn.setup().roots[screen_num].root;
    let pixels = PixelCatalog::from_setup(conn.setup());
    // Get root geometry.
    let geom = conn.get_geometry(root)?.reply()?;
    let w = geom.width as u32;
    let h = geom.height as u32;
    // WSLg / headless XWayland quirk: the X server connects but the root
    // window reports a 0-px geometry until a real output is attached.
    // `get_image` with w/h == 0 yields an empty buffer that later decodes
    // to null/zero dimensions downstream. Fail with an actionable, typed
    // error instead of emitting a 0-px image. See issue #2005.
    if w == 0 || h == 0 {
        anyhow::bail!(
            "X11 root window reports a 0x0 geometry — no usable display to capture.{}",
            crate::no_display_hint()
        );
    }
    let full = Rect { x: 0, y: 0, w, h };
    let (rgba, coverage, provider) = match read_drawable_rgba(&conn, &pixels, root, full, false) {
        Ok(rgba) => (rgba, DisplayCoverage::Screen, "x11_root"),
        Err(e) if is_root_unreadable(&e) => (
            compose_top_level_windows(&conn, &pixels, root, (w, h))?,
            DisplayCoverage::X11WindowsOnly,
            "x11_windows",
        ),
        Err(e) => return Err(e),
    };
    Ok(DisplayFrame::new(
        cua_driver_core::image_utils::encode_rgba_to_png(&rgba, w, h)?,
        coverage,
        provider,
    ))
}

/// Whether the X server refuses pixel reads of the root window. A rootless
/// Xwayland (Hyprland, KWin, WSLg, gamescope) keeps no root framebuffer, so
/// a core `GetImage` on the root fails with BadMatch while the mapped
/// top-level windows stay readable.
pub fn x11_root_unreadable() -> Result<bool> {
    use x11rb::protocol::xproto::ConnectionExt as _;
    let (conn, screen_num) = x11rb::rust_connection::RustConnection::connect(None)
        .map_err(|e| anyhow!("{e}{}", crate::no_display_hint()))?;
    let root = conn.setup().roots[screen_num].root;
    let read = conn
        .get_image(
            x11rb::protocol::xproto::ImageFormat::Z_PIXMAP,
            root,
            0,
            0,
            1,
            1,
            !0u32,
        )?
        .reply();
    match read {
        Ok(_) => Ok(false),
        Err(e) => {
            let e = anyhow::Error::from(e);
            if is_root_unreadable(&e) {
                Ok(true)
            } else {
                Err(e)
            }
        }
    }
}

fn is_root_unreadable(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<x11rb::errors::ReplyError>(),
        Some(x11rb::errors::ReplyError::X11Error(e))
            if e.error_kind == x11rb::protocol::ErrorKind::Match
    )
}

/// A screen rectangle in root coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
}

impl Rect {
    fn intersect(self, other: Rect) -> Option<Rect> {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 =
            (i64::from(self.x) + i64::from(self.w)).min(i64::from(other.x) + i64::from(other.w));
        let y1 =
            (i64::from(self.y) + i64::from(self.h)).min(i64::from(other.y) + i64::from(other.h));
        (x1 > i64::from(x0) && y1 > i64::from(y0)).then(|| Rect {
            x: x0,
            y: y0,
            w: (x1 - i64::from(x0)) as u32,
            h: (y1 - i64::from(y0)) as u32,
        })
    }
}

/// `GetImage` of `rect` (in `drawable`'s own coordinates) decoded to RGBA
/// through the server's pixmap formats and the reply's visual. With `alpha`,
/// a depth-32 reply keeps its alpha channel.
fn read_drawable_rgba(
    conn: &x11rb::rust_connection::RustConnection,
    pixels: &PixelCatalog,
    drawable: u32,
    rect: Rect,
    alpha: bool,
) -> Result<Vec<u8>> {
    use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat};
    checked_capture_dimensions(rect.w, rect.h)?;
    let img = conn
        .get_image(
            ImageFormat::Z_PIXMAP,
            drawable,
            i16::try_from(rect.x)?,
            i16::try_from(rect.y)?,
            u16::try_from(rect.w)?,
            u16::try_from(rect.h)?,
            !0u32,
        )?
        .reply()?;
    let decoder = pixels.decoder(rect.w, rect.h, img.depth, img.visual, |visual| {
        query_direct_colors(conn, drawable, visual)
    })?;
    packed_zpixmap_to_rgba(
        &img.data,
        rect.w,
        rect.h,
        &decoder,
        alpha && img.depth == 32,
    )
}

/// Whether `error` is the reply to a request about a window that was
/// unmapped (BadMatch) or destroyed (BadWindow, BadDrawable) after the tree
/// was read.
fn is_window_gone(error: &anyhow::Error) -> bool {
    use x11rb::protocol::ErrorKind;
    matches!(
        error.downcast_ref::<x11rb::errors::ReplyError>(),
        Some(x11rb::errors::ReplyError::X11Error(e))
            if matches!(e.error_kind, ErrorKind::Match | ErrorKind::Window | ErrorKind::Drawable)
    )
}

/// The desktop as X11 clients see it when the root window cannot be read:
/// every viewable top-level window, painted bottom to top at its place on the
/// screen, over black. Native Wayland surfaces are not part of the X screen,
/// so they are missing and X11 windows under them show through.
fn compose_top_level_windows(
    conn: &x11rb::rust_connection::RustConnection,
    pixels: &PixelCatalog,
    root: u32,
    (screen_w, screen_h): (u32, u32),
) -> Result<Vec<u8>> {
    use x11rb::protocol::xproto::ConnectionExt as _;
    let screen = Rect {
        x: 0,
        y: 0,
        w: screen_w,
        h: screen_h,
    };
    let mut layers = Vec::new();
    // QueryTree lists children bottom to top.
    for window in conn.query_tree(root)?.reply()?.children {
        match read_top_level_window(conn, pixels, window, screen) {
            Ok(Some(layer)) => layers.push(layer),
            Ok(None) => {}
            Err(e) if is_window_gone(&e) => {
                tracing::debug!("X11 window 0x{window:x} went away during desktop capture: {e:#}")
            }
            Err(e) => return Err(e.context(format!("reading X11 window 0x{window:x}"))),
        }
    }
    Ok(paint_layers(screen_w, screen_h, &layers))
}

/// The on-screen part of a viewable top-level `window`, border included, as
/// a layer; `None` for a window that shows nothing.
fn read_top_level_window(
    conn: &x11rb::rust_connection::RustConnection,
    pixels: &PixelCatalog,
    window: u32,
    screen: Rect,
) -> Result<Option<(Rect, Vec<u8>)>> {
    use x11rb::protocol::xproto::{ConnectionExt as _, MapState, WindowClass};
    let attributes = conn.get_window_attributes(window)?.reply()?;
    if attributes.map_state != MapState::VIEWABLE || attributes.class == WindowClass::INPUT_ONLY {
        return Ok(None);
    }
    let geom = conn.get_geometry(window)?.reply()?;
    // geometry x/y is the border's outer corner; GetImage coordinates start
    // inside the border, and a window read may reach into its border.
    let border = u32::from(geom.border_width);
    let outer = Rect {
        x: i32::from(geom.x),
        y: i32::from(geom.y),
        w: u32::from(geom.width) + 2 * border,
        h: u32::from(geom.height) + 2 * border,
    };
    // A window read must lie on the screen, so read only its visible part.
    let Some(visible) = outer.intersect(screen) else {
        return Ok(None);
    };
    let local = Rect {
        x: visible.x - outer.x - border as i32,
        y: visible.y - outer.y - border as i32,
        ..visible
    };
    let rgba = read_drawable_rgba(conn, pixels, window, local, true)?;
    Ok(Some((visible, rgba)))
}

/// Paint RGBA `layers`, each already clipped to the screen, bottom to top on
/// an opaque black `screen_w`x`screen_h` canvas. A layer's alpha is
/// premultiplied, as X11 ARGB visuals carry it.
fn paint_layers(screen_w: u32, screen_h: u32, layers: &[(Rect, Vec<u8>)]) -> Vec<u8> {
    let mut canvas = [0, 0, 0, 255].repeat(screen_w as usize * screen_h as usize);
    for (rect, rgba) in layers {
        let row_len = rect.w as usize * 4;
        for (row, line) in rgba.chunks_exact(row_len).enumerate() {
            let start = ((rect.y as usize + row) * screen_w as usize + rect.x as usize) * 4;
            let target = &mut canvas[start..start + row_len];
            for (dst, src) in target.chunks_exact_mut(4).zip(line.chunks_exact(4)) {
                let keep = 255 - u16::from(src[3]);
                for channel in 0..3 {
                    let under = (u16::from(dst[channel]) * keep + 127) / 255;
                    dst[channel] = (u16::from(src[channel]) + under).min(255) as u8;
                }
            }
        }
    }
    canvas
}

/// Capture a rectangle of the root window (what is on the screen there,
/// override-redirect popups and transient dialogs included) as PNG, keeping
/// Cua's own agent cursor overlay out of the captured pixels. Used for a
/// window whose own drawable would hide the menu or dialog open over it.
/// The rectangle is clipped to the screen.
pub fn screenshot_root_region_png(x: i32, y: i32, width: u32, height: u32) -> Result<Vec<u8>> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::*;
    use x11rb::rust_connection::RustConnection;
    let (png, _report) = cursor_overlay::capture_exclusion::capture_excluding_overlays(
        &crate::overlay_capture::OverlayExcluder,
        |hidden| {
            let (conn, screen_num) = RustConnection::connect(None)
                .map_err(|e| anyhow::anyhow!("{e}{}", crate::no_display_hint()))?;
            let root = conn.setup().roots[screen_num].root;
            let geom = conn.get_geometry(root)?.reply()?;
            let (sw, sh) = (i32::from(geom.width), i32::from(geom.height));
            let x0 = x.clamp(0, sw);
            let y0 = y.clamp(0, sh);
            let x1 = (x.saturating_add(width as i32)).clamp(0, sw);
            let y1 = (y.saturating_add(height as i32)).clamp(0, sh);
            let (w, h) = ((x1 - x0) as u32, (y1 - y0) as u32);
            if w == 0 || h == 0 {
                anyhow::bail!(
                    "window rectangle {x},{y} {width}x{height} lies outside the {sw}x{sh} screen"
                );
            }
            let img = conn
                .get_image(
                    ImageFormat::Z_PIXMAP,
                    root,
                    x0 as i16,
                    y0 as i16,
                    w as u16,
                    h as u16,
                    !0u32,
                )?
                .reply()?;
            let bpp = match img.depth {
                32 | 24 => 4usize,
                _ => anyhow::bail!("Unsupported depth"),
            };
            let mut rgba = Vec::with_capacity((w * h * 4) as usize);
            for chunk in img.data.chunks_exact(bpp) {
                let (b, g, r) = (chunk[0], chunk[1], chunk[2]);
                rgba.extend_from_slice(&[r, g, b, 255]);
            }
            if let Some(hidden) = hidden.filter(|h| !h.residual.is_empty()) {
                crate::overlay_capture::scrub_residual_overlay_region(
                    &mut rgba,
                    x0,
                    y0,
                    w as usize,
                    h as usize,
                    &hidden.residual,
                );
            }
            let png = cua_driver_core::image_utils::encode_rgba_to_png(&rgba, w, h)?;
            Ok::<_, anyhow::Error>((png, cursor_overlay::capture_exclusion::ResidualCheck::Clean))
        },
    )?;
    Ok(png)
}

/// Capture the primary display, returning (base64_png, width, height).
pub fn screenshot_display() -> Result<(String, u32, u32)> {
    let png_bytes = screenshot_display_bytes()?;
    let (w, h) = cua_driver_core::image_utils::png_dimensions(&png_bytes)?;
    Ok((BASE64.encode(&png_bytes), w, h))
}

// PNG/JPEG/resize/crosshair helpers — re-exports of the shared
// `cua_driver_core::image_utils` module. The previous file-local copies were
// near-identical to the macOS and Windows versions; the dedup-audit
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

/// Draw a red crosshair at pixel (cx, cy) on a PNG image and return
/// modified PNG bytes. Used by recording's click-marker callback to
/// produce click.png.
pub fn crosshair_png_bytes(png_bytes: &[u8], cx: f64, cy: f64) -> Result<Vec<u8>> {
    cua_driver_core::image_utils::crosshair_png_bytes(png_bytes, cx, cy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    fn decode_png_rgba(png: &[u8]) -> Vec<u8> {
        image::load_from_memory_with_format(png, image::ImageFormat::Png)
            .expect("decode PNG")
            .to_rgba8()
            .into_raw()
    }

    fn packed_zpixmap_to_png(
        data: &[u8],
        w: u32,
        h: u32,
        decoder: PixelDecoder,
    ) -> Result<Vec<u8>> {
        RawFrame {
            data: data.to_vec(),
            w,
            h,
            decoder,
        }
        .into_image()?
        .into_png()
    }

    #[test]
    fn bgrx_reuses_the_buffer_and_treats_padding_as_opaque() {
        let data = vec![33, 22, 11, 0, 55, 66, 77, 99];
        let origin = data.as_ptr();
        let decoder = PixelDecoder {
            layout: PackedLayout {
                byte_order: ImageOrder::LSB_FIRST,
                bytes_per_pixel: 4,
                stride: 8,
                len: data.len(),
            },
            red_mask: 0xff0000,
            green_mask: 0xff00,
            blue_mask: 0xff,
            direct_colors: None,
        };
        let window = RawFrame {
            data,
            w: 2,
            h: 1,
            decoder,
        };
        let CapturedImage::Rgba(frame) = window.into_image().unwrap() else {
            panic!("encoded the original window before choosing its size")
        };
        assert_eq!(frame.rgba.as_ptr(), origin);
        assert_eq!(frame.rgba, [11, 22, 33, 255, 77, 66, 55, 255]);
    }

    #[test]
    fn zpixmap_decoder_honors_little_endian_24bpp_stride_and_masks() {
        let decoder = PixelDecoder {
            layout: PackedLayout {
                byte_order: ImageOrder::LSB_FIRST,
                bytes_per_pixel: 3,
                stride: 12,
                len: 24,
            },
            red_mask: 0x00ff_0000,
            green_mask: 0x0000_ff00,
            blue_mask: 0x0000_00ff,
            direct_colors: None,
        };
        // Width 3 at 24bpp with 32-bit scanline padding: 9 payload bytes +
        // 3 ignored padding bytes per row. Colors are deliberately varied.
        let packed = [
            0x33, 0x22, 0x11, 0x66, 0x55, 0x44, 0x99, 0x88, 0x77, 0xde, 0xad, 0xbe, 0xcc, 0xbb,
            0xaa, 0xff, 0xee, 0xdd, 0x03, 0x02, 0x01, 0xef, 0xca, 0xfe,
        ];
        let png = packed_zpixmap_to_png(&packed, 3, 2, decoder).expect("decode little-endian");
        assert_eq!(
            decode_png_rgba(&png),
            vec![
                0x11, 0x22, 0x33, 0xff, 0x44, 0x55, 0x66, 0xff, 0x77, 0x88, 0x99, 0xff, 0xaa, 0xbb,
                0xcc, 0xff, 0xdd, 0xee, 0xff, 0xff, 0x01, 0x02, 0x03, 0xff,
            ]
        );
    }

    #[test]
    fn zpixmap_decoder_honors_big_endian_rgb565_masks() {
        let decoder = PixelDecoder {
            layout: PackedLayout {
                byte_order: ImageOrder::MSB_FIRST,
                bytes_per_pixel: 2,
                stride: 4,
                len: 4,
            },
            red_mask: 0xf800,
            green_mask: 0x07e0,
            blue_mask: 0x001f,
            direct_colors: None,
        };
        let packed = [0xf8, 0x00, 0x07, 0xe0];
        let png = packed_zpixmap_to_png(&packed, 2, 1, decoder).expect("decode big-endian");
        assert_eq!(decode_png_rgba(&png), vec![255, 0, 0, 255, 0, 255, 0, 255]);
    }

    #[test]
    fn pixel_catalog_uses_server_bpp_padding_and_rejects_bad_masks() {
        let valid = Visualtype {
            visual_id: 0x21,
            class: VisualClass::TRUE_COLOR,
            bits_per_rgb_value: 8,
            colormap_entries: 256,
            red_mask: 0x00ff_0000,
            green_mask: 0x0000_ff00,
            blue_mask: 0x0000_00ff,
        };
        let mut catalog = PixelCatalog {
            image_byte_order: ImageOrder::LSB_FIRST,
            formats: vec![Format {
                depth: 24,
                bits_per_pixel: 24,
                scanline_pad: 32,
            }],
            visuals: vec![valid],
        };
        let decoder = catalog
            .decoder(3, 2, 24, 0x21, |_| {
                panic!("TrueColor does not query a colormap")
            })
            .expect("valid decoder");
        assert_eq!(decoder.layout.bytes_per_pixel, 3);
        assert_eq!(decoder.layout.stride, 12);
        assert_eq!(decoder.layout.len, 24);

        catalog.visuals[0].red_mask = 0x00f0_f000;
        let err = catalog
            .decoder(3, 2, 24, 0x21, |_| {
                panic!("TrueColor does not query a colormap")
            })
            .err()
            .expect("non-contiguous mask must fail");
        assert!(format!("{err:#}").contains("not contiguous"));
    }

    #[test]
    fn directcolor_decoder_uses_independent_rgb565_indices() {
        let catalog = PixelCatalog {
            image_byte_order: ImageOrder::MSB_FIRST,
            formats: vec![Format {
                depth: 16,
                bits_per_pixel: 16,
                scanline_pad: 32,
            }],
            visuals: vec![Visualtype {
                visual_id: 0x42,
                class: VisualClass::DIRECT_COLOR,
                bits_per_rgb_value: 8,
                colormap_entries: 64,
                red_mask: 0xf800,
                green_mask: 0x07e0,
                blue_mask: 0x001f,
            }],
        };
        let decoder = catalog
            .decoder(1, 1, 16, 0x42, |_| {
                Ok((0..64)
                    .map(|index| [100 + index, 200 - index, index * 2])
                    .collect())
            })
            .expect("DirectColor decoder");
        let png = packed_zpixmap_to_png(&[0x08, 0x43, 0xde, 0xad], 1, 1, decoder)
            .expect("decode independently indexed channels and skip padding");
        assert_eq!(decode_png_rgba(&png), vec![101, 198, 6, 255]);
    }

    #[test]
    fn xid_narrowing_rejects_values_above_x11_range() {
        assert_eq!(xid_to_window(u64::from(u32::MAX)).unwrap(), u32::MAX);
        let err = xid_to_window(u64::from(u32::MAX) + 1).expect_err("overflow must fail");
        assert!(format!("{err:#}").contains("does not fit u32"));
    }

    /// Mapping failure after a server SHM segment exists must run cleanup
    /// exactly once and still surface the original map error.
    #[test]
    fn xshm_mapping_failure_detaches_created_segment() {
        let cleanups = Rc::new(Cell::new(0u32));
        let cleanups_c = Rc::clone(&cleanups);

        let err = map_created_segment_with_cleanup(
            || Err::<(), _>(anyhow!("mmap failed")),
            || {
                cleanups_c.set(cleanups_c.get() + 1);
            },
        )
        .expect_err("map failure must propagate");

        assert_eq!(
            cleanups.get(),
            1,
            "cleanup must run exactly once on map error"
        );
        let msg = format!("{err:#}");
        assert!(
            msg.contains("mmap failed"),
            "original map error must be preserved, got: {msg}"
        );
    }

    #[test]
    fn xshm_same_display_unsupported_blocked_before_retry_deadline() {
        let t0 = Instant::now();
        let mut state =
            XShmState::unsupported_after_init_failure(":0".into(), "connect refused".into(), t0);
        let before = t0 + Duration::from_secs(29);
        let err = state
            .consume_init_backoff(":0", before)
            .expect_err("must stay blocked before deadline");
        assert_eq!(err, "connect refused");
        match &state {
            XShmState::Unsupported {
                display,
                reason,
                retry_after,
            } => {
                assert_eq!(display, ":0");
                assert_eq!(reason, "connect refused");
                assert_eq!(*retry_after, t0 + XSHM_INIT_RETRY_BACKOFF);
            }
            XShmState::Uninit | XShmState::Ready(_) => {
                panic!("expected Unsupported still cached before deadline")
            }
        }
    }

    #[test]
    fn xshm_same_display_unsupported_becomes_uninit_at_retry_deadline() {
        let t0 = Instant::now();
        let mut state = XShmState::unsupported_after_init_failure(
            ":0".into(),
            "shm_query_version failed".into(),
            t0,
        );
        let at_deadline = t0 + XSHM_INIT_RETRY_BACKOFF;
        state
            .consume_init_backoff(":0", at_deadline)
            .expect("deadline must make same DISPLAY probeable");
        assert!(
            matches!(state, XShmState::Uninit),
            "expired backoff must reset to Uninit"
        );
    }

    #[test]
    fn xshm_different_display_unsupported_is_immediately_probeable() {
        let t0 = Instant::now();
        let mut state =
            XShmState::unsupported_after_init_failure(":0".into(), "init failed on :0".into(), t0);
        // Still well inside the 30s window for :0.
        let now = t0 + Duration::from_secs(1);
        state
            .consume_init_backoff(":1", now)
            .expect("DISPLAY change must ignore prior backoff");
        assert!(
            matches!(state, XShmState::Uninit),
            "different DISPLAY must reset Unsupported to Uninit"
        );
    }

    #[test]
    fn xshm_success_short_circuits_other_linux_capture_backends() {
        use std::rc::Rc;

        let png = cua_driver_core::image_utils::encode_rgba_to_png(&[255, 0, 0, 255], 1, 1)
            .expect("1x1 PNG");
        assert!(!png.is_empty());

        let xshm_calls = Rc::new(Cell::new(0u32));
        let xgetimage_calls = Rc::new(Cell::new(0u32));
        let imagemagick_calls = Rc::new(Cell::new(0u32));

        let xshm_calls_c = Rc::clone(&xshm_calls);
        let xgetimage_calls_c = Rc::clone(&xgetimage_calls);
        let imagemagick_calls_c = Rc::clone(&imagemagick_calls);
        let png_ret = png.clone();

        let result = capture_window_with_backends(
            42,
            move |xid| {
                xshm_calls_c.set(xshm_calls_c.get() + 1);
                assert_eq!(xid, 42);
                Ok(CapturedImage::Png(png_ret))
            },
            move |_xid| {
                xgetimage_calls_c.set(xgetimage_calls_c.get() + 1);
                Err(anyhow::anyhow!("XGetImage must not be invoked"))
            },
            move |_xid| {
                imagemagick_calls_c.set(imagemagick_calls_c.get() + 1);
                Err(anyhow::anyhow!("ImageMagick must not be invoked"))
            },
        );

        assert_eq!(result.expect("xshm success"), CapturedImage::Png(png));
        assert_eq!(xshm_calls.get(), 1);
        assert_eq!(xgetimage_calls.get(), 0);
        assert_eq!(imagemagick_calls.get(), 0);
    }

    #[test]
    fn capture_cascade_preserves_every_backend_error() {
        let err = capture_window_with_backends(
            42,
            |_| Err(anyhow!("shm transport disconnected")),
            |_| Err(anyhow!("get-image bad drawable")),
            |_| Err(anyhow!("import executable unavailable")),
        )
        .expect_err("all failures must be returned");
        let message = format!("{err:#}");
        assert!(message.contains("shm transport disconnected"));
        assert!(message.contains("get-image bad drawable"));
        assert!(message.contains("import executable unavailable"));
    }

    #[test]
    fn empty_fast_paths_fall_through_to_imagemagick() {
        let png = vec![1, 2, 3];
        let result = capture_window_with_backends(
            42,
            |_| Ok(CapturedImage::Png(Vec::new())),
            |_| Ok(CapturedImage::Png(Vec::new())),
            |_| Ok(png.clone()),
        )
        .expect("fallback succeeds");
        assert_eq!(result, CapturedImage::Png(png));
    }

    struct LiveFixture {
        conn: x11rb::rust_connection::RustConnection,
        window: u32,
    }

    struct XvfbServer {
        child: Option<std::process::Child>,
    }

    impl XvfbServer {
        fn start(display: &str) -> Self {
            let mut child = Command::new("Xvfb")
                .args([
                    display,
                    "-screen",
                    "0",
                    "640x480x24",
                    "-ac",
                    // The readiness probe drops its connection before the
                    // fixture connects. Do not reset in that empty-client gap.
                    "-noreset",
                    "-nolisten",
                    "tcp",
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("start restart-test Xvfb");
            for _ in 0..100 {
                if x11rb::rust_connection::RustConnection::connect(Some(display)).is_ok() {
                    return Self { child: Some(child) };
                }
                if let Some(status) = child.try_wait().expect("poll restart-test Xvfb") {
                    panic!("restart-test Xvfb exited before ready: {status}");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = child.kill();
            let _ = child.wait();
            panic!("restart-test Xvfb did not become ready on {display}");
        }

        fn stop(&mut self) {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    impl Drop for XvfbServer {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn create_live_fixture(display: &str, width: u16, height: u16) -> LiveFixture {
        use x11rb::protocol::xproto::{ConnectionExt as _, CreateWindowAux, WindowClass};
        use x11rb::rust_connection::RustConnection;

        let (conn, screen_num) = RustConnection::connect(Some(display)).expect("connect fixture");
        let screen = &conn.setup().roots[screen_num];
        let window = conn.generate_id().expect("generate window id");
        conn.create_window(
            screen.root_depth,
            window,
            screen.root,
            0,
            0,
            width,
            height,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new().background_pixel(0x0011_2233),
        )
        .expect("create_window request")
        .check()
        .expect("create_window sync check");
        conn.map_window(window)
            .expect("map_window request")
            .check()
            .expect("map_window sync check");
        let fixture = LiveFixture { conn, window };
        paint_live_fixture(&fixture, width, height);
        fixture
    }

    fn paint_live_fixture(fixture: &LiveFixture, width: u16, height: u16) {
        use x11rb::protocol::xproto::{ConnectionExt as _, CreateGCAux, Rectangle};

        let split1 = width / 3;
        let split2 = width.saturating_mul(2) / 3;
        for (pixel, rectangle) in [
            (
                0x00_17_5b_a8,
                Rectangle {
                    x: 0,
                    y: 0,
                    width: split1,
                    height,
                },
            ),
            (
                0x00_c4_3d_52,
                Rectangle {
                    x: split1 as i16,
                    y: 0,
                    width: split2 - split1,
                    height,
                },
            ),
            (
                0x00_2d_b8_71,
                Rectangle {
                    x: split2 as i16,
                    y: 0,
                    width: width - split2,
                    height,
                },
            ),
        ] {
            let gc = fixture.conn.generate_id().expect("generate GC id");
            fixture
                .conn
                .create_gc(gc, fixture.window, &CreateGCAux::new().foreground(pixel))
                .expect("create_gc request")
                .check()
                .expect("create_gc sync check");
            fixture
                .conn
                .poly_fill_rectangle(fixture.window, gc, &[rectangle])
                .expect("poly_fill_rectangle request")
                .check()
                .expect("poly_fill_rectangle sync check");
            fixture.conn.free_gc(gc).expect("free_gc request");
        }
        fixture.conn.flush().expect("flush fixture paint");
        fixture
            .conn
            .get_input_focus()
            .expect("fixture sync request")
            .reply()
            .expect("fixture sync reply");
    }

    /// DirectColor pixels index independently mutable red, green and blue maps.
    /// A non-linear map and a map-only update distinguish correct capture from
    /// treating the pixel masks as TrueColor intensities or caching the palette.
    #[test]
    #[ignore = "requires a live X11 server with DirectColor and MIT-SHM 1.2"]
    fn live_directcolor_capture_tracks_window_colormap() {
        use x11rb::protocol::xproto::{
            ColorFlag, Coloritem, ColormapAlloc, ConnectionExt as _, CreateWindowAux, WindowClass,
        };
        use x11rb::rust_connection::RustConnection;

        let display = std::env::var("DISPLAY").expect("DISPLAY must be set");
        let (conn, screen_num) = RustConnection::connect(Some(&display)).expect("connect fixture");
        let screen = &conn.setup().roots[screen_num];
        let visual = screen
            .allowed_depths
            .iter()
            .filter(|depth| depth.depth == 24)
            .flat_map(|depth| &depth.visuals)
            .find(|visual| {
                visual.class == VisualClass::DIRECT_COLOR
                    && visual.red_mask == 0xff0000
                    && visual.green_mask == 0xff00
                    && visual.blue_mask == 0xff
            })
            .expect("24-bit DirectColor visual");
        let colormap = conn.generate_id().expect("colormap id");
        conn.create_colormap(ColormapAlloc::ALL, colormap, screen.root, visual.visual_id)
            .unwrap()
            .check()
            .unwrap();
        let window = conn.generate_id().expect("window id");
        conn.create_window(
            24,
            window,
            screen.root,
            0,
            0,
            67,
            43,
            0,
            WindowClass::INPUT_OUTPUT,
            visual.visual_id,
            &CreateWindowAux::new()
                .background_pixel(0x175ba8)
                .border_pixel(0)
                .colormap(colormap),
        )
        .unwrap()
        .check()
        .unwrap();
        conn.map_window(window).unwrap().check().unwrap();
        let fixture = LiveFixture { conn, window };
        paint_live_fixture(&fixture, 67, 43);
        let mut shm = XShmSession::connect(display.clone()).expect("connect SHM capture");
        let mut xget = XGetImageSession::connect(display).expect("connect XGetImage capture");
        for phase in 0..2u16 {
            let colors: Vec<_> = (0..256u16)
                .map(|index| Coloritem {
                    pixel: u32::from(index) * 0x010101,
                    red: ((index + 73 + phase * 19) % 256) * 257,
                    green: (255 - index) * 257,
                    blue: ((index * 3 + phase * 31) % 256) * 257,
                    flags: ColorFlag::RED | ColorFlag::GREEN | ColorFlag::BLUE,
                })
                .collect();
            fixture
                .conn
                .store_colors(colormap, &colors)
                .unwrap()
                .check()
                .unwrap();
            for frame in [
                shm.capture_raw(u64::from(window))
                    .expect("DirectColor SHM capture"),
                xget.capture_raw(u64::from(window))
                    .expect("DirectColor XGetImage capture"),
            ] {
                let png = raw_frame_png(frame);
                assert_eq!(
                    cua_driver_core::image_utils::png_dimensions(&png).unwrap(),
                    (67, 43)
                );
                let rgba = decode_png_rgba(&png);
                for (x, indices) in [
                    (0, [0x17u16, 0x5b, 0xa8]),
                    (33, [0xc4, 0x3d, 0x52]),
                    (66, [0x2d, 0xb8, 0x71]),
                ] {
                    assert_eq!(
                        &rgba[x * 4..x * 4 + 4],
                        &[
                            ((indices[0] + 73 + phase * 19) % 256) as u8,
                            (255 - indices[1]) as u8,
                            ((indices[2] * 3 + phase * 31) % 256) as u8,
                            255,
                        ]
                    );
                }
            }
        }
        fixture
            .conn
            .destroy_window(window)
            .unwrap()
            .check()
            .unwrap();
        fixture
            .conn
            .free_colormap(colormap)
            .unwrap()
            .check()
            .unwrap();
    }

    fn raw_frame_png(frame: RawFrame) -> Vec<u8> {
        frame
            .into_image()
            .unwrap()
            .into_png()
            .expect("encode raw frame")
    }

    fn percentile_micros(samples: &mut [u128], percentile: usize) -> u128 {
        samples.sort_unstable();
        samples[(samples.len() - 1) * percentile / 100]
    }

    /// Live correctness and bounded-performance evidence against three Xvfb
    /// servers. The fixture uses nontrivial colors and a non-power-of-two row
    /// width, then proves MIT-SHM and XGetImage decode to identical pixels,
    /// survive resize and DISPLAY switches, reuse one warm segment, and detach
    /// it before replacement. CreateSegment is FD-backed MIT-SHM 1.2, so no
    /// SysV `IPC_RMID` lifecycle exists in this implementation.
    #[test]
    #[ignore = "requires two live X11 servers with MIT-SHM 1.2"]
    fn live_xshm_matches_xgetimage_across_resize_reconnect_and_repetition() {
        use x11rb::connection::Connection;
        use x11rb::protocol::shm::ConnectionExt as _;
        use x11rb::protocol::xproto::{ConfigureWindowAux, ConnectionExt as _, ImageFormat};

        const W1: u16 = 67;
        const H1: u16 = 43;
        const W2: u16 = 131;
        const H2: u16 = 79;
        const REPEATS: usize = 40;
        const IMPORT_REPEATS: usize = 10;

        let display = std::env::var("DISPLAY").expect("DISPLAY must be set");
        let second_display =
            std::env::var("CUA_X11_SECOND_DISPLAY").expect("CUA_X11_SECOND_DISPLAY must be set");
        let restart_display =
            std::env::var("CUA_X11_RESTART_DISPLAY").expect("CUA_X11_RESTART_DISPLAY must be set");
        assert_ne!(
            display, second_display,
            "tests require distinct DISPLAY values"
        );
        assert_ne!(display, restart_display, "restart DISPLAY must be distinct");
        assert_ne!(
            second_display, restart_display,
            "restart DISPLAY must be distinct"
        );
        let fixture = create_live_fixture(&display, W1, H1);
        let second_fixture = create_live_fixture(&second_display, W1, H1);

        let mut xshm = XShmSession::connect(display.clone()).expect("connect XShm session");
        let ver = xshm
            .conn
            .shm_query_version()
            .expect("shm_query_version request")
            .reply()
            .expect("shm_query_version reply");
        assert!(
            ver.major_version > 1 || (ver.major_version == 1 && ver.minor_version >= 2),
            "MIT-SHM {}.{} < 1.2",
            ver.major_version,
            ver.minor_version
        );

        let mut xget = XGetImageSession::connect(display.clone()).expect("connect XGetImage");
        let shm_png = raw_frame_png(
            xshm.capture_raw(u64::from(fixture.window))
                .expect("initial XShm capture"),
        );
        let xget_png = raw_frame_png(
            xget.capture_raw(u64::from(fixture.window))
                .expect("initial XGetImage capture"),
        );
        let import_png = capture_via_import(u64::from(fixture.window))
            .expect("initial ImageMagick capture oracle");
        let shm_rgba = decode_png_rgba(&shm_png);
        assert_eq!(shm_rgba, decode_png_rgba(&xget_png));
        assert_eq!(shm_rgba, decode_png_rgba(&import_png));
        assert_eq!(&shm_rgba[0..4], &[0x17, 0x5b, 0xa8, 0xff]);
        let middle = ((usize::from(H1 / 2) * usize::from(W1) + usize::from(W1 / 2)) * 4)
            ..((usize::from(H1 / 2) * usize::from(W1) + usize::from(W1 / 2)) * 4 + 4);
        assert_eq!(&shm_rgba[middle], &[0xc4, 0x3d, 0x52, 0xff]);

        let warm_seg = xshm.buffer.as_ref().expect("warm SHM buffer").seg;
        let mut shm_micros = Vec::with_capacity(REPEATS);
        let mut xget_micros = Vec::with_capacity(REPEATS);
        let mut import_micros = Vec::with_capacity(IMPORT_REPEATS);
        for _ in 0..REPEATS {
            let started = Instant::now();
            let frame = xshm
                .capture_raw(u64::from(fixture.window))
                .expect("repeated XShm capture");
            let _ = raw_frame_png(frame);
            shm_micros.push(started.elapsed().as_micros());
            assert_eq!(xshm.buffer.as_ref().expect("reused buffer").seg, warm_seg);

            let started = Instant::now();
            let frame = xget
                .capture_raw(u64::from(fixture.window))
                .expect("repeated XGetImage capture");
            let _ = raw_frame_png(frame);
            xget_micros.push(started.elapsed().as_micros());
        }
        for _ in 0..IMPORT_REPEATS {
            let started = Instant::now();
            let _ = capture_via_import(u64::from(fixture.window))
                .expect("repeated ImageMagick capture");
            import_micros.push(started.elapsed().as_micros());
        }

        fixture
            .conn
            .configure_window(
                fixture.window,
                &ConfigureWindowAux::new()
                    .width(u32::from(W2))
                    .height(u32::from(H2)),
            )
            .expect("resize request")
            .check()
            .expect("resize reply");
        paint_live_fixture(&fixture, W2, H2);
        let resized_shm = raw_frame_png(
            xshm.capture_raw(u64::from(fixture.window))
                .expect("resized XShm capture"),
        );
        let resized_xget = raw_frame_png(
            xget.capture_raw(u64::from(fixture.window))
                .expect("resized XGetImage capture"),
        );
        let resized_import = capture_via_import(u64::from(fixture.window))
            .expect("resized ImageMagick capture oracle");
        assert_eq!(
            decode_png_rgba(&resized_shm),
            decode_png_rgba(&resized_xget)
        );
        assert_eq!(
            decode_png_rgba(&resized_shm),
            decode_png_rgba(&resized_import)
        );
        assert_eq!(
            cua_driver_core::image_utils::png_dimensions(&resized_shm).unwrap(),
            (u32::from(W2), u32::from(H2))
        );
        let resized_seg = xshm.buffer.as_ref().expect("resized SHM buffer").seg;
        assert_ne!(resized_seg, warm_seg, "growth must replace the segment");

        // Explicit detach is synchronous. Reusing the old XID must be rejected
        // by the server while the connection remains healthy.
        xshm.detach_buffer().expect("detach resized segment");
        let detached = xshm
            .conn
            .shm_get_image(
                fixture.window,
                0,
                0,
                W2,
                H2,
                !0u32,
                u8::from(ImageFormat::Z_PIXMAP),
                resized_seg,
                0,
            )
            .expect("detached-segment request")
            .reply();
        assert!(detached.is_err(), "server accepted a detached SHM segment");
        xshm.capture_raw(u64::from(fixture.window))
            .expect("capture allocates replacement after detach");

        let mut shm_state = XShmState::Ready(Box::new(xshm));
        ensure_xshm_ready(&mut shm_state, &second_display).expect("switch XShm DISPLAY");
        let second_shm = match &mut shm_state {
            XShmState::Ready(session) => {
                assert_eq!(session.display, second_display);
                raw_frame_png(
                    session
                        .capture_raw(u64::from(second_fixture.window))
                        .expect("capture on second XShm DISPLAY"),
                )
            }
            _ => panic!("XShm state not ready after DISPLAY switch"),
        };
        let mut xget_state = Some(xget);
        ensure_xgetimage_ready(&mut xget_state, &second_display).expect("switch XGetImage DISPLAY");
        let second_xget = raw_frame_png(
            xget_state
                .as_mut()
                .expect("second XGetImage session")
                .capture_raw(u64::from(second_fixture.window))
                .expect("capture on second XGetImage DISPLAY"),
        );
        assert_eq!(decode_png_rgba(&second_shm), decode_png_rgba(&second_xget));

        // Prove that a cached connection failure retries once, returns the
        // state to Uninit when the server remains unavailable, then recovers
        // after a server restart at the exact same DISPLAY value.
        let mut restart_server = XvfbServer::start(&restart_display);
        let restart_fixture = create_live_fixture(&restart_display, W1, H1);
        let mut restart_state = XShmState::Uninit;
        capture_raw_via_xshm_state(
            &mut restart_state,
            &restart_display,
            u64::from(restart_fixture.window),
        )
        .expect("initial capture on restart DISPLAY");
        restart_server.stop();
        let disconnected = match capture_raw_via_xshm_state(
            &mut restart_state,
            &restart_display,
            u64::from(restart_fixture.window),
        ) {
            Ok(_) => panic!("capture must fail while restart DISPLAY is down"),
            Err(error) => error,
        };
        assert!(
            format!("{disconnected:#}").contains("capture failed after reconnect"),
            "unexpected disconnect error: {disconnected:#}"
        );
        assert!(matches!(restart_state, XShmState::Uninit));
        drop(restart_fixture);

        restart_server = XvfbServer::start(&restart_display);
        let restarted_fixture = create_live_fixture(&restart_display, W1, H1);
        let restarted_shm = raw_frame_png(
            capture_raw_via_xshm_state(
                &mut restart_state,
                &restart_display,
                u64::from(restarted_fixture.window),
            )
            .expect("capture after same-DISPLAY server restart"),
        );
        let mut restarted_xget = XGetImageSession::connect(restart_display.clone())
            .expect("connect restarted XGetImage");
        let restarted_xget = raw_frame_png(
            restarted_xget
                .capture_raw(u64::from(restarted_fixture.window))
                .expect("XGetImage capture after server restart"),
        );
        assert_eq!(
            decode_png_rgba(&restarted_shm),
            decode_png_rgba(&restarted_xget)
        );
        drop(restart_state);
        drop(restarted_fixture);
        restart_server.stop();

        let shm_p50 = percentile_micros(&mut shm_micros, 50);
        let shm_p95 = percentile_micros(&mut shm_micros, 95);
        let xget_p50 = percentile_micros(&mut xget_micros, 50);
        let xget_p95 = percentile_micros(&mut xget_micros, 95);
        let import_p50 = percentile_micros(&mut import_micros, 50);
        let import_p95 = percentile_micros(&mut import_micros, 95);
        assert!(
            shm_p95.saturating_mul(2) < import_p95,
            "MIT-SHM p95 ({shm_p95}us) must be less than half the ImageMagick p95 ({import_p95}us)"
        );
        println!(
            "CAPTURE_EVIDENCE {{\"display\":\"{}\",\"second_display\":\"{}\",\"restart_display\":\"{}\",\"fast_samples\":{},\"import_samples\":{},\"width\":{},\"height\":{},\"xshm_p50_us\":{},\"xshm_p95_us\":{},\"xgetimage_p50_us\":{},\"xgetimage_p95_us\":{},\"imagemagick_p50_us\":{},\"imagemagick_p95_us\":{},\"performance_bound\":\"xshm_p95_lt_half_imagemagick_p95\",\"pixel_equivalent\":true,\"imagemagick_equivalent\":true,\"resize_equivalent\":true,\"segment_reused\":true,\"detach_verified\":true,\"display_switch_verified\":true,\"server_restart_verified\":true}}",
            display,
            second_display,
            restart_display,
            REPEATS,
            IMPORT_REPEATS,
            W1,
            H1,
            shm_p50,
            shm_p95,
            xget_p50,
            xget_p95,
            import_p50,
            import_p95
        );

        let _ = fixture.conn.destroy_window(fixture.window);
        let _ = fixture.conn.flush();
        let _ = second_fixture.conn.destroy_window(second_fixture.window);
        let _ = second_fixture.conn.flush();
    }

    fn rect(x: i32, y: i32, w: u32, h: u32) -> Rect {
        Rect { x, y, w, h }
    }

    #[test]
    fn rect_intersection_clips_to_the_screen() {
        let screen = rect(0, 0, 100, 50);
        assert_eq!(
            rect(-10, 40, 30, 30).intersect(screen),
            Some(rect(0, 40, 20, 10))
        );
        assert_eq!(
            rect(90, -5, 20, 10).intersect(screen),
            Some(rect(90, 0, 10, 5))
        );
        assert_eq!(rect(100, 0, 10, 10).intersect(screen), None);
        assert_eq!(rect(-20, 0, 20, 10).intersect(screen), None);
    }

    #[test]
    fn composed_desktop_paints_later_windows_over_earlier_ones_on_black() {
        let red = [255, 0, 0, 255];
        let blue = [0, 0, 255, 255];
        let bottom = (rect(0, 0, 2, 2), red.repeat(4));
        let top = (rect(1, 1, 2, 1), blue.repeat(2));
        let canvas = paint_layers(4, 3, &[bottom, top]);
        let black = [0, 0, 0, 255];
        let expected: Vec<u8> = [
            red, red, black, black, //
            red, blue, blue, black, //
            black, black, black, black,
        ]
        .concat();
        assert_eq!(canvas, expected);
    }

    #[test]
    fn composed_desktop_shows_lower_windows_through_transparent_argb_pixels() {
        let red = [255, 0, 0, 255];
        let bottom = (rect(0, 0, 3, 1), red.repeat(3));
        // Premultiplied: clear, half-covering blue, opaque blue.
        let argb = (
            rect(0, 0, 3, 1),
            [[0, 0, 0, 0], [0, 0, 128, 128], [0, 0, 255, 255]].concat(),
        );
        let canvas = paint_layers(3, 1, &[bottom, argb]);
        assert_eq!(
            canvas,
            [[255, 0, 0, 255], [127, 0, 128, 255], [0, 0, 255, 255]].concat()
        );
    }

    #[test]
    fn argb_decoding_keeps_the_bits_outside_the_rgb_masks_as_alpha() {
        let decoder = PixelDecoder {
            layout: PackedLayout {
                byte_order: ImageOrder::LSB_FIRST,
                bytes_per_pixel: 4,
                stride: 8,
                len: 8,
            },
            red_mask: 0x00ff_0000,
            green_mask: 0x0000_ff00,
            blue_mask: 0x0000_00ff,
            direct_colors: None,
        };
        // 0x80102030 then 0x00000000, little-endian.
        let packed = [0x30, 0x20, 0x10, 0x80, 0, 0, 0, 0];
        assert_eq!(
            packed_zpixmap_to_rgba(&packed, 2, 1, &decoder, true).unwrap(),
            vec![0x10, 0x20, 0x30, 0x80, 0, 0, 0, 0]
        );
        assert_eq!(
            packed_zpixmap_to_rgba(&packed, 2, 1, &decoder, false).unwrap(),
            vec![0x10, 0x20, 0x30, 255, 0, 0, 0, 255]
        );
    }

    #[test]
    fn window_races_are_told_apart_from_other_read_failures() {
        let x11_error = |error_kind| {
            anyhow::Error::from(x11rb::errors::ReplyError::X11Error(
                x11rb::x11_utils::X11Error {
                    error_kind,
                    error_code: 0,
                    sequence: 2,
                    bad_value: 0,
                    minor_opcode: 0,
                    major_opcode: 73,
                    extension_name: None,
                    request_name: Some("GetImage"),
                },
            ))
        };
        use x11rb::protocol::ErrorKind;
        for gone in [ErrorKind::Match, ErrorKind::Window, ErrorKind::Drawable] {
            assert!(is_window_gone(&x11_error(gone)), "{gone:?}");
        }
        assert!(!is_window_gone(&x11_error(ErrorKind::Alloc)));
        assert!(!is_window_gone(&anyhow!(
            "unknown X11 visual 0x42 for depth 32"
        )));
    }

    #[test]
    fn only_a_badmatch_reply_marks_the_root_unreadable() {
        let x11_error = |error_kind, error_code| {
            anyhow::Error::from(x11rb::errors::ReplyError::X11Error(
                x11rb::x11_utils::X11Error {
                    error_kind,
                    error_code,
                    sequence: 2,
                    bad_value: 1242,
                    minor_opcode: 0,
                    major_opcode: 73,
                    extension_name: None,
                    request_name: Some("GetImage"),
                },
            ))
        };
        assert!(is_root_unreadable(&x11_error(
            x11rb::protocol::ErrorKind::Match,
            8
        )));
        assert!(!is_root_unreadable(&x11_error(
            x11rb::protocol::ErrorKind::Drawable,
            9
        )));
        assert!(!is_root_unreadable(&anyhow!("connection reset")));
    }

    /// The desktop capture shows top-level windows where they are on the
    /// screen, stacked as the server stacks them. Run it under rootless
    /// Xwayland (`Xwayland -rootless` inside a Wayland compositor, where a
    /// root `GetImage` fails with BadMatch, #2932) and under Xvfb (where the
    /// root is read directly). Only the composed frame reports
    /// [`DisplayCoverage::X11WindowsOnly`].
    #[test]
    #[ignore = "requires a live X11 server (Xvfb or rootless Xwayland)"]
    fn live_desktop_capture_shows_stacked_windows_at_their_screen_position() {
        use x11rb::protocol::xproto::{ConnectionExt as _, CreateWindowAux, WindowClass};
        use x11rb::rust_connection::RustConnection;
        use x11rb::wrapper::ConnectionExt as _;

        let (conn, screen_num) = RustConnection::connect(None).expect("connect");
        let screen = conn.setup().roots[screen_num].clone();
        let pixel = |rgb: u32| -> u32 {
            let visual = screen
                .allowed_depths
                .iter()
                .flat_map(|depth| depth.visuals.iter())
                .find(|visual| visual.visual_id == screen.root_visual)
                .expect("root visual");
            let place = |component: u32, mask: u32| {
                let max = mask >> mask.trailing_zeros();
                ((component * max / 255) << mask.trailing_zeros()) & mask
            };
            place(rgb >> 16 & 0xff, visual.red_mask)
                | place(rgb >> 8 & 0xff, visual.green_mask)
                | place(rgb & 0xff, visual.blue_mask)
        };
        let window = |x: i16, y: i16, w: u16, h: u16, border: u16, rgb: u32| {
            let id = conn.generate_id().unwrap();
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                id,
                screen.root,
                x,
                y,
                w,
                h,
                border,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new()
                    .override_redirect(1)
                    .background_pixel(pixel(rgb))
                    .border_pixel(pixel(0x00ff00)),
            )
            .unwrap()
            .check()
            .unwrap();
            conn.map_window(id).unwrap().check().unwrap();
            id
        };
        // The bottom window's 4 px green border spans x 40..168, y 30..118.
        let bottom = window(40, 30, 120, 80, 4, 0xff0000);
        let top = window(100, 60, 120, 80, 0, 0x0000ff);
        conn.sync().unwrap();
        // Let the server and any compositor show both windows.
        std::thread::sleep(Duration::from_millis(500));

        let DisplayFrame { png, coverage, .. } =
            screenshot_display_bytes_x11().expect("desktop capture");
        // A frame composed from the X11 windows says so (#7582).
        let expected = if x11_root_unreadable().expect("root probe") {
            DisplayCoverage::X11WindowsOnly
        } else {
            DisplayCoverage::Screen
        };
        assert_eq!(coverage, expected);
        let image = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
            .expect("decode")
            .to_rgb8();
        assert_eq!(
            image.dimensions(),
            (
                u32::from(screen.width_in_pixels),
                u32::from(screen.height_in_pixels)
            )
        );
        let at = |x, y| image.get_pixel(x, y).0;
        assert_eq!(at(41, 31), [0, 255, 0], "bottom window border");
        assert_eq!(at(50, 40), [255, 0, 0], "bottom window alone");
        assert_eq!(at(150, 100), [0, 0, 255], "top window over the bottom one");
        assert_eq!(at(210, 130), [0, 0, 255], "top window alone");
        assert_ne!(at(10, 10), [255, 0, 0], "outside both windows");
        assert_ne!(at(10, 10), [0, 0, 255], "outside both windows");

        conn.destroy_window(top).unwrap();
        conn.destroy_window(bottom).unwrap();
        conn.sync().unwrap();
    }
}

/// The only path from output pixels to a scoped window observation.
pub(crate) mod crop {
    //! The only generic path from output pixels to a window. Both observations
    //! must agree, including layout, identity and absence of an obstruction.
    //! niri has an additional fractional-geometry proof in its own adapter.

    use super::{CaptureRefusal as Refusal, WindowPixels};
    use crate::inventory::{self, Placement, Provider, WindowRecord};
    use crate::layout::{FrameOutput, LayoutSnapshot, Output};
    use anyhow::Result;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Plan {
        output: String,
        revision: [u8; 32],
        transform: u32,
        logical: Placement,
        oriented_size: (u32, u32),
        pixels: (u32, u32, u32, u32),
    }

    fn overlaps(a: Placement, b: Placement) -> bool {
        let axis = |l: i32, w: u32, r: i32, d: u32| {
            i64::from(l) < i64::from(r) + i64::from(d) && i64::from(r) < i64::from(l) + i64::from(w)
        };
        axis(a.x, a.width, b.x, b.width) && axis(a.y, a.height, b.y, b.height)
    }

    fn contained(r: Placement, o: &FrameOutput) -> bool {
        let axis = |l: i32, w: u32, r: i32, d: u32| {
            l >= r && i64::from(l) + i64::from(w) <= i64::from(r) + i64::from(d)
        };
        axis(r.x, r.width, o.x, o.width) && axis(r.y, r.height, o.y, o.height)
    }

    fn plan(
        target: &WindowRecord,
        others: &[WindowRecord],
        layout: &LayoutSnapshot,
    ) -> Result<Plan> {
        target.require_exact()?;
        if !matches!(target.provider, Provider::Sway | Provider::Umbriel)
            || !target.info.is_on_screen
        {
            return Err(Refusal::Identity.into());
        }
        let r = target
            .placement
            .filter(|r| r.width > 0 && r.height > 0)
            .ok_or(Refusal::Identity)?;
        let mut candidates = layout
            .outputs
            .iter()
            .filter(|o| o.powered && contained(r, &o.rect));
        let output = candidates.next().ok_or(Refusal::Spanning)?;
        if candidates.next().is_some() || output.rect.name.is_empty() {
            return Err(Refusal::Spanning.into());
        }
        for other in others
            .iter()
            .filter(|w| w.info.is_on_screen && w.key != target.key)
        {
            if matches!((target.info.z_index,other.info.z_index),(Some(front),Some(back)) if front>back)
            {
                continue;
            }
            if other
                .placement
                .is_none_or(|candidate| overlaps(r, candidate))
            {
                return Err(Refusal::Occluded.into());
            }
        }
        let oriented_size = output_size(output)?;
        // Require integral, wholly owned device pixels. Rounding outwards at
        // a fractional edge could include the neighbour's first column.
        let pixel = |v: i64, logical: u32, physical: u32| -> Result<u32> {
            let value = v.checked_mul(i64::from(physical)).ok_or(Refusal::Scale)?;
            if logical == 0 || value % i64::from(logical) != 0 {
                return Err(Refusal::Scale.into());
            }
            Ok(u32::try_from(value / i64::from(logical)).map_err(|_| Refusal::Scale)?)
        };
        let o = &output.rect;
        let pixels = (
            pixel(i64::from(r.x) - i64::from(o.x), o.width, oriented_size.0)?,
            pixel(i64::from(r.y) - i64::from(o.y), o.height, oriented_size.1)?,
            pixel(i64::from(r.width), o.width, oriented_size.0)?,
            pixel(i64::from(r.height), o.height, oriented_size.1)?,
        );
        Ok(Plan {
            output: o.name.clone(),
            transform: output.transform,
            logical: r,
            revision: layout.revision,
            oriented_size,
            pixels,
        })
    }

    pub(super) fn output_size(o: &Output) -> Result<(u32, u32)> {
        let (w, h) = crate::wayland::logical_output_size(o.mode, o.transform);
        let agrees = |d: u32, logical: u32| {
            d > 0 && logical > 0 && (f64::from(d) - f64::from(logical) * o.scale).abs() <= 1.0
        };
        if !agrees(w, o.rect.width) || !agrees(h, o.rect.height) || o.transform > 7 {
            return Err(Refusal::Scale.into());
        }
        Ok((w, h))
    }

    fn current(target: &WindowRecord, layout: &LayoutSnapshot) -> Result<Plan> {
        let owner = target.require_exact()?;
        let listing = inventory::list(None)?;
        if listing.partial_reason.is_some() || listing.provider != target.provider {
            return Err(Refusal::Identity.into());
        }
        let mut matches = listing.windows.iter().filter(|r| r.key == target.key);
        let observed = matches.next().ok_or(Refusal::Identity)?;
        if matches.next().is_some() || observed.require_exact()? != owner {
            return Err(Refusal::Identity.into());
        }
        if target.placement != observed.placement {
            return Err(Refusal::Changed.into());
        }
        plan(observed, &listing.windows, layout)
    }

    fn checked_crop(before: &Plan, after: &Plan, source: &[u8]) -> Result<WindowPixels> {
        if before != after {
            return Err(Refusal::Changed.into());
        }
        if super::png_dimensions_pub(source)? != before.oriented_size {
            return Err(Refusal::Scale.into());
        }
        let (x, y, w, h) = before.pixels;
        let frame = image::load_from_memory_with_format(source, image::ImageFormat::Png)?;
        if w == 0
            || h == 0
            || x.checked_add(w).is_none_or(|x| x > frame.width())
            || y.checked_add(h).is_none_or(|y| y > frame.height())
        {
            return Err(Refusal::Scale.into());
        }
        let mut image = frame.crop_imm(x, y, w, h);
        let r = before.logical;
        if (r.width, r.height) != (w, h) {
            image = image.resize_exact(r.width, r.height, image::imageops::FilterType::Triangle);
        }
        let mut encoded = std::io::Cursor::new(Vec::new());
        image.write_to(&mut encoded, image::ImageFormat::Png)?;
        Ok(WindowPixels::crop(
            encoded.into_inner(),
            "wlr_screencopy",
            before.output.clone(),
            before.revision,
        ))
    }

    pub(crate) fn verified(record: &WindowRecord, layout: &LayoutSnapshot) -> Result<WindowPixels> {
        let before = current(record, layout)?;
        let source = crate::wayland::overlay::without_cursor(|| {
            crate::wayland::named_output(&before.output, before.transform)
        })?;
        let live = LayoutSnapshot::current().map_err(|_| Refusal::Changed)?;
        if live.revision != before.revision {
            return Err(Refusal::Changed.into());
        }
        let after = current(record, &live)?;
        checked_crop(&before, &after, &source)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::layout::{DesktopFrame, Provider as LayoutProvider};

        fn sample() -> (LayoutSnapshot, WindowRecord) {
            let rect = FrameOutput {
                name: "left".into(),
                x: -200,
                y: 10,
                width: 200,
                height: 100,
            };
            let output = Output {
                rect: rect.clone(),
                mode: (400, 200),
                transform: 0,
                scale: 2.0,
                powered: true,
            };
            let layout = LayoutSnapshot::new(
                LayoutProvider::XdgOutput,
                DesktopFrame {
                    x: rect.x,
                    y: rect.y,
                    width: rect.width,
                    height: rect.height,
                    outputs: vec![rect],
                    scale: 2.0,
                },
                vec![output],
            )
            .unwrap();
            let record = WindowRecord::new(
                layout.generation,
                Provider::Sway,
                crate::x11::WindowInfo {
                    xid: 5,
                    pid: Some(std::process::id()),
                    app_name: "app".into(),
                    title: "t".into(),
                    x: -150,
                    y: 20,
                    width: 70,
                    height: 40,
                    is_on_screen: true,
                    z_index: None,
                },
            );
            (layout, record)
        }
        fn refused<T: std::fmt::Debug>(result: Result<T>, reason: Refusal) {
            assert_eq!(result.unwrap_err().downcast_ref::<Refusal>(), Some(&reason));
        }
        #[test]
        fn sway_unknown_stacking_or_hidden_or_unplaced_cannot_supply_pixels() {
            let (layout, mut target) = sample();
            let mut sibling = target.clone();
            sibling.key.id += 1;
            refused(
                plan(&target, &[sibling.clone()], &layout),
                Refusal::Occluded,
            );
            target.info.z_index = Some(1);
            sibling.info.z_index = Some(1);
            refused(
                plan(&target, &[sibling.clone()], &layout),
                Refusal::Occluded,
            );
            sibling.info.z_index = Some(0);
            assert!(plan(&target, &[sibling.clone()], &layout).is_ok());
            sibling.info.z_index = None;
            sibling.placement.as_mut().unwrap().x += 70;
            assert!(plan(&target, &[sibling.clone()], &layout).is_ok());
            sibling.placement = None;
            refused(plan(&target, &[sibling], &layout), Refusal::Occluded);
            target.info.is_on_screen = false;
            refused(plan(&target, &[], &layout), Refusal::Identity);
            target.info.is_on_screen = true;
            target.provider = Provider::Wlr;
            refused(plan(&target, &[], &layout), Refusal::Identity);
        }

        #[test]
        fn spanning_mismatched_scale_transform_and_output_change_fail_closed() {
            let (mut layout, mut target) = sample();
            let proof = plan(&target, &[], &layout).unwrap();
            let mut changed = proof.clone();
            changed.revision[0] ^= 1;
            refused(checked_crop(&proof, &changed, &[]), Refusal::Changed);
            let bad = cua_driver_core::image_utils::encode_rgba_to_png(&[0; 4], 1, 1).unwrap();
            refused(checked_crop(&proof, &proof, &bad), Refusal::Scale);
            layout.outputs[0].transform = 1;
            refused(plan(&target, &[], &layout), Refusal::Scale);
            layout.outputs[0].mode = (200, 400);
            assert!(plan(&target, &[], &layout).is_ok());
            layout.outputs[0].scale = 1.0;
            refused(plan(&target, &[], &layout), Refusal::Scale);
            target.placement.as_mut().unwrap().x = -60;
            refused(plan(&target, &[], &layout), Refusal::Spanning);
        }

        #[test]
        fn scaled_crop_uses_only_pixels_owned_by_window_even_with_negative_origin() {
            let (layout, target) = sample();
            let proof = plan(&target, &[], &layout).unwrap();
            assert_eq!(proof.pixels, (100, 20, 140, 80));
            let mut rgba = image::RgbaImage::from_pixel(400, 200, image::Rgba([19, 0, 0, 255]));
            for y in 20..100 {
                for x in 100..240 {
                    rgba.put_pixel(x, y, image::Rgba([0, 88, 0, 255]));
                }
            }
            let png =
                cua_driver_core::image_utils::encode_rgba_to_png(rgba.as_raw(), 400, 200).unwrap();
            let image = checked_crop(&proof, &proof, &png)
                .unwrap()
                .image
                .into_png()
                .unwrap();
            let crop = image::load_from_memory(&image).unwrap().into_rgba8();
            assert_eq!(crop.dimensions(), (70, 40));
            assert!(crop.pixels().all(|px| px.0 == [0, 88, 0, 255]));
        }
    }
}

mod projection {
    //! Project both indexed and display-only rows into the actual delivered
    //! pixels. Do not resolve a second window or query a new accessibility tree.

    use super::CaptureMap;
    use crate::atspi::{Grounding, LocalRect};
    use crate::inventory::Provider;
    use crate::layout::space::{CapturePx, Point, WindowLocal};
    use cua_driver_contract::WindowObservation;
    use serde_json::{json, Value};

    type PixelRect = (i64, i64, i64, i64);
    type Rect = (f64, f64, f64, f64);

    struct Projection {
        local_size: (u32, u32),
        delivered: (u32, u32),
    }

    impl Projection {
        fn project(&self, (x, y, w, h): Rect) -> Option<PixelRect> {
            let (ow, oh) = self.local_size;
            let (dw, dh) = self.delivered;
            if [ow, oh, dw, dh].contains(&0)
                || w <= 0.0
                || h <= 0.0
                || ![x, y, w, h].iter().all(|v| v.is_finite())
            {
                return None;
            }
            let sx = f64::from(dw) / f64::from(ow);
            let sy = f64::from(dh) / f64::from(oh);
            let local = Point::<WindowLocal, f64>::new(x, y);
            let (x, y) = local.xy();
            let (x, y) = Point::<CapturePx, f64>::new(x * sx, y * sy).xy();
            let result = (
                x.round() as i64,
                y.round() as i64,
                (w * sx).round() as i64,
                (h * sy).round() as i64,
            );
            (result.2 > 0 && result.3 > 0).then_some(result)
        }

        fn local(&self, rect: &LocalRect) -> Option<PixelRect> {
            let (x, y) = rect.origin.xy();
            self.project((x.into(), y.into(), rect.size.0.into(), rect.size.1.into()))
        }
    }
    fn annotate(entry: &mut Value, pixels: Option<PixelRect>) {
        if let Some((x, y, w, h)) = pixels {
            entry["screenshot_frame"] = json!({"x":x,"y":y,"w":w,"h":h});
        }
    }

    impl CaptureMap {
        pub(crate) fn project(
            &self,
            delivered: (u32, u32),
            elements: &mut [Value],
            observations: &[WindowObservation],
            grounding: Option<&Grounding>,
        ) -> Result<Vec<Option<PixelRect>>, &'static str> {
            let basis = self.basis.ok_or("surface_identity_unproven")?;
            let projection = Projection {
                local_size: self.local_size,
                delivered,
            };
            if basis.provider == Provider::X11 {
                let (x, y) = self.origin.ok_or("window_geometry_unavailable")?;
                return Ok(project_x11(&projection, (x, y), elements, observations));
            }
            let tree = grounding.ok_or("ambiguous_accessible_root")?;
            if tree.basis != basis {
                return Err("window_changed_during_walk");
            }
            for entry in elements {
                let frame = entry["element_index"]
                    .as_u64()
                    .and_then(|index| usize::try_from(index).ok())
                    .and_then(|index| tree.elements.get(&index))
                    .and_then(|rect| projection.local(rect));
                annotate(entry, frame);
            }
            Ok((0..observations.len())
                .map(|index| {
                    tree.observations
                        .get(&index)
                        .and_then(|rect| projection.local(rect))
                })
                .collect())
        }
    }

    fn project_x11(
        projection: &Projection,
        origin: (i32, i32),
        elements: &mut [Value],
        observations: &[WindowObservation],
    ) -> Vec<Option<PixelRect>> {
        let (ww, wh) = projection.local_size;
        let window = (origin.0, origin.1, ww as i32, wh as i32);
        let dip = dip_window_frame(window, elements);
        let (root, (ox, oy), scale) = match dip {
            Some((root, origin, scale)) => (Some(elements[root]["frame"].clone()), origin, scale),
            None => (None, (f64::from(origin.0), f64::from(origin.1)), 1.0),
        };
        let local = |x: f64, y: f64, w: f64, h: f64| {
            ((x - ox) * scale, (y - oy) * scale, w * scale, h * scale)
        };
        for entry in elements {
            let f = &entry["frame"];
            let pixels = if root.as_ref() == Some(f) {
                Some((
                    0,
                    0,
                    projection.delivered.0.into(),
                    projection.delivered.1.into(),
                ))
            } else if let [Some(x), Some(y), Some(w), Some(h)] =
                ["x", "y", "w", "h"].map(|key| f[key].as_f64())
            {
                projection.project(local(x, y, w, h))
            } else {
                None
            };
            annotate(entry, pixels);
        }
        // The screen units of display-only rows cannot be inferred from a
        // different toolkit's device-independent root.
        if dip.is_some() {
            return Vec::new();
        }
        observations
            .iter()
            .map(|row| {
                let f = row.frame.as_ref()?;
                projection.project(local(f.x, f.y, f.w, f.h))
            })
            .collect()
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::atspi::Measured;
        use crate::inventory::{Placement, WindowBasis, WindowKey};
        use crate::session::ProcessInstance;

        fn basis() -> WindowBasis {
            WindowBasis {
                key: WindowKey {
                    generation: 7,
                    id: 12,
                },
                owner: ProcessInstance {
                    pid: 4,
                    start_time: 10,
                },
                size: (400, 301),
                content_offset: (0, 0),
                provider: Provider::Niri,
            }
        }

        #[test]
        fn unplaced_and_placed_windows_have_same_local_pixels_but_only_placed_have_screen_bounds() {
            let basis = basis();
            for placement in [
                None,
                Some(Placement {
                    x: -250,
                    y: 10,
                    width: 400,
                    height: 301,
                }),
            ] {
                let measured = Measured {
                    actions: vec![(4, 40, 60, 8, 20)],
                    ..Default::default()
                }
                .ground(basis, placement);
                if placement.is_none() {
                    assert!(measured.actions.is_empty())
                } else {
                    assert_eq!(measured.actions, vec![(4, -210, 70, 8, 20)])
                }
                let map = CaptureMap {
                    basis: Some(basis),
                    key: basis.key,
                    native: None,
                    origin: placement.map(|r| (r.x, r.y)),
                    local_size: basis.size,
                };
                let mut elements = vec![json!({"element_index":4}), json!({"element_index":3})];
                map.project((200, 151), &mut elements, &[], measured.local.as_ref())
                    .unwrap();
                assert_eq!(
                    elements[0]["screenshot_frame"],
                    json!({"x":20,"y":30,"w":4,"h":10})
                );
                assert!(elements[1].get("screenshot_frame").is_none());
                assert!(elements[0].get("frame").is_none());
            }
        }

        #[test]
        fn equal_sizes_cannot_join_a_reused_pid_sibling_or_restarted_session() {
            let basis = basis();
            let measured = Measured {
                actions: vec![(1, 2, 3, 4, 5)],
                ..Default::default()
            }
            .ground(basis, None);
            for change in 0..5 {
                let mut changed = basis;
                match change {
                    0 => changed.owner.start_time += 1,
                    1 => changed.key.id += 1,
                    2 => changed.key.generation += 1,
                    3 => changed.content_offset.0 += 1,
                    _ => changed.size.1 += 1,
                }
                let map = CaptureMap {
                    basis: Some(changed),
                    key: changed.key,
                    native: None,
                    origin: None,
                    local_size: changed.size,
                };
                let mut elements = vec![json!({"element_index":1})];
                assert!(map
                    .project((200, 151), &mut elements, &[], measured.local.as_ref())
                    .is_err());
                assert!(elements[0].get("screenshot_frame").is_none());
            }
        }
    }
    /// The window's top-level frame when its frames are in DIPs: its position in
    /// `elements`, its origin, and the X11 pixels per DIP. Chromium under a device
    /// scale reports AT-SPI extents in DIPs while its X11 window is in device
    /// pixels, so its frame is the X11 window rectangle divided by that scale.
    /// Only the shallowest top-level frames are windows; an application-wide tree
    /// holds several, and one that matches the window in pixels means no scale.
    fn dip_window_frame(
        window: (i32, i32, i32, i32),
        elements: &[Value],
    ) -> Option<(usize, (f64, f64), f64)> {
        let (wx, wy, ww, wh) = window;
        let top_level_depth = |entry: &Value| {
            let role = entry["role"].as_str()?.to_ascii_lowercase();
            let top_level = matches!(role.as_str(), "frame" | "window" | "dialog");
            (top_level && entry.get("frame").is_some())
                .then(|| entry["depth"].as_u64())
                .flatten()
        };
        let depth = elements.iter().filter_map(top_level_depth).min()?;
        let window = [wx, wy, ww, wh].map(f64::from);
        let fits: Vec<(usize, [f64; 4], f64)> = elements
            .iter()
            .enumerate()
            .filter(|(_, entry)| top_level_depth(entry) == Some(depth))
            .filter_map(|(index, entry)| {
                let frame = &entry["frame"];
                let [x, y, w, h] = ["x", "y", "w", "h"].map(|key| frame[key].as_f64());
                let frame = [x?, y?, w?, h?];
                Some((index, frame, fitting_scale(frame, window)?))
            })
            .collect();
        if fits.iter().any(|(_, _, scale)| *scale == 1.0) {
            return None;
        }
        // Of several DIP frames, the one closest to the window is its own.
        let miss = |frame: &[f64; 4], scale: f64| -> f64 {
            frame
                .iter()
                .zip(window)
                .map(|(f, w)| (f * scale - w).abs())
                .sum()
        };
        fits.into_iter()
            .min_by(|a, b| miss(&a.1, a.2).total_cmp(&miss(&b.1, b.2)))
            .map(|(index, frame, scale)| (index, (frame[0], frame[1]), scale))
    }

    /// The X11 pixels per frame unit, at least 1, that map `frame` onto `window`
    /// as `[x, y, w, h]`, or `None` when no scale does. Frames are whole units, so
    /// each value may miss by up to one unit: `|f * scale - w| <= scale`. 1 when
    /// it fits; otherwise the width ratio, held inside what every value allows.
    fn fitting_scale(frame: [f64; 4], window: [f64; 4]) -> Option<f64> {
        let (mut low, mut high) = (1.0_f64, f64::INFINITY);
        for (f, w) in frame.into_iter().zip(window) {
            if f * w < 0.0 {
                return None;
            }
            let (f, w) = (f.abs(), w.abs());
            low = low.max(w / (f + 1.0));
            if f > 1.0 {
                high = high.min(w / (f - 1.0));
            }
        }
        if low > high || frame[2] <= 0.0 || frame[3] <= 0.0 {
            return None;
        }
        Some(if low == 1.0 {
            1.0
        } else {
            (window[2] / frame[2]).clamp(low, high)
        })
    }

    #[cfg(test)]
    mod x11_screenshot_frame_tests {
        use super::{project_x11, Projection};
        use serde_json::json;

        fn frames(
            window: (i32, i32, i32, i32),
            elements: Vec<serde_json::Value>,
        ) -> Vec<serde_json::Value> {
            let delivered = (window.2 as u32, window.3 as u32);
            let mut elements = elements;
            project_x11(
                &Projection {
                    local_size: delivered,
                    delivered,
                },
                (window.0, window.1),
                &mut elements,
                &[],
            );
            elements
                .into_iter()
                .map(|entry| entry["screenshot_frame"].clone())
                .collect()
        }

        // #6935: Electron at device scale 2 on X11, its window at (1040,440)
        // with a 1840x1360 native capture.
        #[test]
        fn dip_frames_map_onto_the_device_pixel_capture() {
            let elements = vec![
                json!({"role": "frame", "depth": 0, "frame": {"x": 520, "y": 220, "w": 920, "h": 680}}),
                json!({"role": "push button", "depth": 1, "frame": {"x": 1390, "y": 220, "w": 50, "h": 30}}),
            ];
            assert_eq!(
                frames((1040, 440, 1840, 1360), elements),
                vec![
                    json!({"x": 0, "y": 0, "w": 1840, "h": 1360}),
                    json!({"x": 1740, "y": 0, "w": 100, "h": 60}),
                ]
            );
        }

        #[test]
        fn pixel_frames_keep_the_window_origin() {
            let elements = vec![
                json!({"role": "frame", "depth": 0, "frame": {"x": 520, "y": 220, "w": 920, "h": 680}}),
                json!({"role": "push button", "depth": 1, "frame": {"x": 1390, "y": 220, "w": 50, "h": 30}}),
            ];
            assert_eq!(
                frames((520, 220, 920, 680), elements),
                vec![
                    json!({"x": 0, "y": 0, "w": 920, "h": 680}),
                    json!({"x": 870, "y": 0, "w": 50, "h": 30}),
                ]
            );
        }

        #[test]
        fn a_smaller_frame_elsewhere_is_not_a_device_scale() {
            // A dialog half the window's size that does not sit at half its
            // origin belongs to another window, not a scaled copy of this one.
            let elements = vec![
                json!({"role": "dialog", "depth": 0, "frame": {"x": 700, "y": 400, "w": 460, "h": 340}}),
                json!({"role": "push button", "depth": 1, "frame": {"x": 720, "y": 420, "w": 50, "h": 30}}),
            ];
            assert_eq!(
                frames((520, 220, 920, 680), elements)[1],
                json!({"x": 200, "y": 200, "w": 50, "h": 30})
            );
        }

        #[test]
        fn only_the_window_s_own_frame_shows_a_device_scale() {
            // The window's frame matches its X11 rectangle; a half-size dialog
            // at its origin is not this window's frame in DIPs.
            let elements = vec![
                json!({"role": "frame", "depth": 0, "frame": {"x": 0, "y": 0, "w": 1920, "h": 1080}}),
                json!({"role": "dialog", "depth": 1, "frame": {"x": 0, "y": 0, "w": 960, "h": 540}}),
            ];
            assert_eq!(
                frames((0, 0, 1920, 1080), elements.clone())[0],
                json!({"x": 0, "y": 0, "w": 1920, "h": 1080})
            );
            // Element order does not pick the window frame.
            let other_window_first = elements.into_iter().rev().collect();
            assert_eq!(
                frames((0, 0, 1920, 1080), other_window_first)[1],
                json!({"x": 0, "y": 0, "w": 1920, "h": 1080})
            );
        }

        #[test]
        fn a_nested_dialog_is_not_a_window_frame() {
            let elements = vec![
                json!({"role": "frame", "depth": 0, "frame": {"x": 0, "y": 0, "w": 1280, "h": 720}}),
                json!({"role": "dialog", "depth": 1, "frame": {"x": 0, "y": 0, "w": 1920, "h": 1080}}),
            ];
            assert_eq!(
                frames((0, 0, 2560, 1440), elements)[0],
                json!({"x": 0, "y": 0, "w": 2560, "h": 1440})
            );
        }

        #[test]
        fn the_dip_root_spans_the_capture_despite_rounding() {
            let elements = vec![
                json!({"role": "frame", "depth": 0, "frame": {"x": 520, "y": 220, "w": 920, "h": 680}}),
            ];
            assert_eq!(
                frames((1040, 440, 1840, 1361), elements)[0],
                json!({"x": 0, "y": 0, "w": 1840, "h": 1361})
            );
        }

        #[test]
        fn an_odd_dip_width_still_fits_a_far_origin() {
            // 801 pixels are 400.5 DIPs, reported as 401.
            let elements = vec![
                json!({"role": "frame", "depth": 0, "frame": {"x": 960, "y": 220, "w": 401, "h": 300}}),
            ];
            assert_eq!(
                frames((1920, 440, 801, 600), elements)[0],
                json!({"x": 0, "y": 0, "w": 801, "h": 600})
            );
        }

        #[test]
        fn the_closest_dip_frame_is_the_window_s() {
            let elements = vec![
                json!({"role": "frame", "depth": 0, "frame": {"x": 961, "y": 220, "w": 401, "h": 300}}),
                json!({"role": "frame", "depth": 0, "frame": {"x": 960, "y": 220, "w": 400, "h": 300}}),
            ];
            assert_eq!(
                frames((1920, 440, 800, 600), elements)[1],
                json!({"x": 0, "y": 0, "w": 800, "h": 600})
            );
        }

        #[test]
        fn identical_window_frames_both_span_the_capture() {
            // Two maximized windows on an odd-height work area: 1055 pixels are
            // 527.5 DIPs, reported as 528.
            let root = json!({"x": 0, "y": 0, "w": 960, "h": 528});
            let elements = vec![
                json!({"role": "frame", "depth": 0, "frame": root}),
                json!({"role": "frame", "depth": 0, "frame": root}),
            ];
            let capture = json!({"x": 0, "y": 0, "w": 1920, "h": 1055});
            assert_eq!(
                frames((0, 0, 1920, 1055), elements),
                vec![capture.clone(), capture]
            );
        }

        #[test]
        fn an_application_wide_tree_finds_the_scaled_window_frame() {
            // Two DPR-2 windows: the walk could not scope DIP extents to the
            // X11 window, so it offers both frames.
            let elements = vec![
                json!({"role": "frame", "depth": 0, "frame": {"x": 0, "y": 0, "w": 400, "h": 300}}),
                json!({"role": "frame", "depth": 0, "frame": {"x": 520, "y": 220, "w": 920, "h": 680}}),
            ];
            assert_eq!(
                frames((1040, 440, 1840, 1360), elements)[1],
                json!({"x": 0, "y": 0, "w": 1840, "h": 1360})
            );
        }

        #[test]
        fn an_odd_pixel_origin_maps_the_frame_to_the_capture_origin() {
            let elements = vec![
                json!({"role": "frame", "depth": 0, "frame": {"x": 520, "y": 220, "w": 920, "h": 680}}),
            ];
            assert_eq!(
                frames((1041, 441, 1840, 1360), elements)[0],
                json!({"x": 0, "y": 0, "w": 1840, "h": 1360})
            );
        }
    }
}

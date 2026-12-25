// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window, output and display screenshots: which route may read a surface, and
//! how its pixels are identified before they are returned.

use super::connection::{dispatch_until, sync_by, wayland_connection, State};
use super::frame::DesktopFrame;
use super::identity::listed_pid_ownership;
use super::identity::windows as ids;
use super::{
    cua_compositor_capture, ext_screencopy, ext_toplevel, hyprland, kwin_access, kwin_capture,
    niri, portal_screenshot, shell_helper, shm, umbriel_ipc, window_tree,
};
use crate::capture::{pixels, rgba_frame};
use crate::routes::{Backend, Outcome};
use cua_driver_core::image_utils::{CapturedImage, RgbaFrame};

// ── Capture (native screencopy + grim fallback) ──────────────────────────────

/// Capture the first output through wlroots. Some compositors only expose
/// an output to grim, which already returns encoded bytes.
pub(super) fn capture_output() -> anyhow::Result<CapturedImage> {
    match screencopy_output(None) {
        Ok((frame, _)) => Ok(CapturedImage::Rgba(frame)),
        Err(e) => {
            tracing::warn!("native screencopy failed, falling back to grim: {e}");
            capture_via_grim().map(CapturedImage::Png)
        }
    }
}

/// Shell out to `grim -t png -` — the wlroots reference screenshot tool. Kept
/// as the last-resort fallback for compositors that hide screencopy.
fn capture_via_grim() -> anyhow::Result<Vec<u8>> {
    let out = std::process::Command::new("grim")
        .args(["-t", "png", "-"])
        .output()?;
    if !out.status.success() {
        anyhow::bail!("grim failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    if out.stdout.is_empty() {
        anyhow::bail!("grim produced no output");
    }
    Ok(out.stdout)
}

/// Copy the named output, or the first one advertised by the compositor.
fn screencopy_output(wanted: Option<&str>) -> anyhow::Result<(RgbaFrame, Option<String>)> {
    // The whole copy, connection included, waits at most this long.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    // On niri every round trip is bounded by it as well, so a stalled niri
    // ends the capture at the deadline instead of hanging it.
    let niri = niri::is_session();
    let bounded = niri.then_some(deadline);
    let conn = wayland_connection(niri)?;
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let mut state = State::default();
    sync_by(&conn, &mut queue, &mut state, bounded)?;
    sync_by(&conn, &mut queue, &mut state, bounded)?; // outputs report their Mode

    let manager = state
        .scrcopy_manager
        .clone()
        .ok_or_else(|| anyhow::anyhow!("compositor does not expose zwlr_screencopy_manager_v1"))?;
    let shm = state
        .shm
        .clone()
        .ok_or_else(|| anyhow::anyhow!("compositor does not expose wl_shm"))?;
    let output = match wanted {
        Some(name) => state
            .outputs
            .iter()
            .find(|(_, output_name)| output_name.as_deref() == Some(name))
            .map(|(output, _)| output.clone())
            .ok_or_else(|| anyhow::anyhow!("compositor exposed no wl_output named {name:?}"))?,
        None => state
            .output
            .clone()
            .ok_or_else(|| anyhow::anyhow!("compositor exposed no wl_output to capture"))?,
    };

    let frame = manager.capture_output(0, &output, &qh, ());
    // Drain Buffer / Flags events; spin until Ready or Failed (or timeout).
    dispatch_until(&mut queue, &mut state, deadline, "screencopy buffer", |s| {
        s.capture.failed || s.capture.ready || s.capture.buffer.is_some()
    })?;
    let params = state
        .capture
        .buffer
        .filter(|_| !state.capture.failed && !state.capture.ready)
        .ok_or_else(|| anyhow::anyhow!("screencopy failed before buffer negotiation"))?;
    let buffer = shm::Buffer::create(&shm, &qh, params)?;
    frame.copy(&buffer.object);
    dispatch_until(&mut queue, &mut state, deadline, "screencopy frame", |s| {
        s.capture.failed || s.capture.ready
    })?;
    frame.destroy();
    if state.capture.failed {
        anyhow::bail!("compositor signalled screencopy failure");
    }
    let frame = buffer.read(state.capture.y_invert)?.into_rgba()?;
    let name = state
        .outputs
        .iter()
        .find(|(handle, _)| handle == &output)
        .and_then(|(_, name)| name.clone());
    Ok((frame, name))
}

/// A Wayland output crop cannot prove which surface supplied its pixels. This
/// is especially unsafe for off-workspace XWayland windows: their X11 geometry
/// can crop the active workspace at the requested coordinates.
#[derive(Debug)]
pub struct SurfaceIdentityUnproven {
    window_id: u64,
    reason: std::borrow::Cow<'static, str>,
}

impl std::fmt::Display for SurfaceIdentityUnproven {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "surface_identity_unproven: Wayland capture cannot prove pixels belong to window {}: {}",
            self.window_id, self.reason
        )
    }
}

impl std::error::Error for SurfaceIdentityUnproven {}

pub fn is_surface_identity_unproven(error: &anyhow::Error) -> bool {
    error.downcast_ref::<SurfaceIdentityUnproven>().is_some()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct WaylandWindowCrop {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

fn surface_identity_unproven(
    window_id: u64,
    reason: impl Into<std::borrow::Cow<'static, str>>,
) -> anyhow::Error {
    SurfaceIdentityUnproven {
        window_id,
        reason: reason.into(),
    }
    .into()
}

fn attested_wayland_crop(
    xid: u64,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    visible: bool,
) -> anyhow::Result<WaylandWindowCrop> {
    if !visible {
        return Err(surface_identity_unproven(
            xid,
            "the compositor reports the surface is not visible on the active workspace",
        ));
    }
    if width == 0 || height == 0 {
        return Err(surface_identity_unproven(
            xid,
            "the compositor reports empty surface geometry",
        ));
    }
    Ok(WaylandWindowCrop {
        x,
        y,
        width,
        height,
    })
}

/// Resolve a crop only from compositor-owned metadata that also proves the
/// surface is present on the currently rendered workspace. X11 geometry and
/// AT-SPI bounds are intentionally insufficient: an off-workspace XWayland
/// window retains both while the output contains another application's pixels.
fn wayland_window_crop(xid: u64) -> anyhow::Result<WaylandWindowCrop> {
    if let Some(window) = window_tree::by_id(xid) {
        return attested_wayland_crop(
            xid,
            window.x,
            window.y,
            window.width,
            window.height,
            window.visible,
        );
    }
    Err(surface_identity_unproven(
        xid,
        "no compositor-attested window geometry is available",
    ))
}

/// Copy the toplevel an ext-foreign-toplevel-list window_id names, or `None`
/// when the window was not listed through that protocol. When an explicit
/// `pid` is provided, fail closed unless that PID is the live, verified owner
/// of `xid`.
fn ext_toplevel_capture(xid: u64, pid: Option<u32>) -> Option<anyhow::Result<RgbaFrame>> {
    if let Some(identifier) = ext_toplevel::identifier_for(xid) {
        if let Some(pid) = pid {
            if let Err(error) = crate::foreign_toplevel_pid::verify_capture_ownership(
                pid,
                xid,
                listed_pid_ownership(pid, xid),
            ) {
                return Some(Err(error));
            }
        }
        return Some(ext_screencopy::screenshot_toplevel(&identifier));
    }
    if !umbriel_ipc::is_session() {
        return None;
    }
    let window = umbriel_ipc::list_windows().and_then(|ws| ws.into_iter().find(|w| w.id == xid));
    if let Some(pid) = pid {
        let recorded_instance = ids()
            .owner(xid)
            .filter(|&(p, _)| p == pid)
            .map(|(_, start)| start);
        let ownership = crate::foreign_toplevel_pid::umbriel_window_pid_ownership(
            pid,
            window.as_ref().map(|w| w.pid),
            recorded_instance,
            crate::proc_fs::process_instance_id,
            crate::proc_fs::is_process_live,
        );
        if let Err(error) =
            crate::foreign_toplevel_pid::verify_capture_ownership(pid, xid, ownership)
        {
            return Some(Err(error));
        }
    }
    let window_tree::Surface::Umbriel { identifier } = window?.surface else {
        return None;
    };
    Some(ext_screencopy::screenshot_toplevel(&identifier))
}

/// The compositor's own copy of an ext-listed toplevel. No crop is needed,
/// and a refused copy must not fall back to output pixels.
fn ext_toplevel_window(xid: u64, capture: Option<anyhow::Result<RgbaFrame>>) -> Outcome<RgbaFrame> {
    match capture {
        Some(capture) => capture
            .map_err(|error| {
                surface_identity_unproven(xid, format!("ext toplevel capture: {error:#}"))
            })
            .into(),
        None => Outcome::NotApplicable,
    }
}

/// Crop the display capture to the window's compositor-attested geometry,
/// failing closed before any capture when the geometry is unproven.
fn crop_attested_window(
    xid: u64,
    wayland_crop: impl FnOnce(u64) -> anyhow::Result<WaylandWindowCrop>,
    display_capture: impl FnOnce() -> anyhow::Result<CapturedImage>,
) -> anyhow::Result<RgbaFrame> {
    let crop = wayland_crop(xid)?;
    crop_to_rect(
        pixels(display_capture()?)?,
        crop.x,
        crop.y,
        crop.width,
        crop.height,
        &format!("Wayland window {xid}"),
    )
}

impl Backend {
    /// Capture window `xid` on this route. Wayland crops output pixels only
    /// when compositor metadata proves that the requested surface is
    /// currently rendered; otherwise it fails closed.
    pub(crate) fn capture_window(
        self,
        xid: u64,
        pid: Option<u32>,
    ) -> Outcome<(
        CapturedImage,
        Option<cursor_overlay::capture_exclusion::AgentOverlayCapture>,
    )> {
        let frame = match self {
            Backend::KWin => {
                if !kwin_capture::knows_window(xid) {
                    return Outcome::NotApplicable;
                }
                kwin_capture::capture(xid, pid)
                    .map_err(|error| {
                        tracing::debug!("KWin window capture refused: {error:#}");
                        if error.is::<kwin_capture::WindowMinimized>() {
                            return error;
                        }
                        surface_identity_unproven(xid, "KWin could not capture this exact window")
                    })
                    .into()
            }
            Backend::Hyprland => hyprland::capture(xid, pid)
                .map_err(|error| {
                    tracing::debug!("Hyprland target capture refused: {error:#}");
                    surface_identity_unproven(
                        xid,
                        "Hyprland target identity or toplevel export could not be verified",
                    )
                })
                .into(),
            Backend::Niri => {
                if !niri::is_session() {
                    return Outcome::NotApplicable;
                }
                niri_window_capture(xid, pid).into()
            }
            Backend::Injected => cua_compositor_capture::capture(xid, pid)
                .map_err(|error| {
                    surface_identity_unproven(xid, format!("cua-compositor: {error:#}"))
                })
                .into(),
            Backend::Gnome => {
                return Outcome::optional(
                    gnome_window_capture(xid, shell_helper::screenshot_window(xid, pid))
                        .transpose(),
                )
                .map(|bytes| (CapturedImage::Png(bytes), None))
            }
            Backend::Ext => ext_toplevel_window(xid, ext_toplevel_capture(xid, pid)),
            Backend::Wlr => crop_attested_window(xid, wayland_window_crop, || {
                crate::desktop::desktop()
                    .capture_display()
                    .map(|(image, _)| image)
            })
            .into(),
            Backend::Portal | Backend::Sway | Backend::Umbriel => Outcome::NotApplicable,
            Backend::X11 => {
                return crate::capture::screenshot_window_image_with_overlay_report(xid)
                    .map(|(image, report)| (image, Some(report)))
                    .into();
            }
        };
        frame.map(|frame| (CapturedImage::Rgba(frame), None))
    }
}

/// A verified GNOME helper is the only GNOME window route: its `CaptureWindow`
/// (API 9) snapshots the window's own actor, so a covering window never shows.
/// An older helper and a refused capture both refuse; a stage crop would show
/// whatever covers the window. `None` means no verified helper, so the caller
/// takes another route.
fn gnome_window_capture(
    xid: u64,
    capture: shell_helper::WindowCapture,
) -> Option<anyhow::Result<Vec<u8>>> {
    match capture {
        shell_helper::WindowCapture::Png(png) => Some(Ok(png)),
        shell_helper::WindowCapture::Unavailable => Some(Err(surface_identity_unproven(
            xid,
            "the GNOME helper could not capture this window (minimized, closed, \
             or the screen is locked)",
        ))),
        shell_helper::WindowCapture::HelperTooOld { api } => Some(Err(surface_identity_unproven(
            xid,
            gnome_helper_too_old_reason(api),
        ))),
        shell_helper::WindowCapture::NoHelper => None,
    }
}

fn gnome_helper_too_old_reason(api: Option<u32>) -> String {
    let loaded = match api {
        Some(api) => format!("the loaded GNOME helper is API {api}"),
        None => "the loaded GNOME helper did not report its API version".to_owned(),
    };
    format!(
        "{loaded}; window capture needs API {} or newer. Re-run the Cua Driver \
         installer, then log out and back in so GNOME Shell loads the new helper",
        shell_helper::WINDOW_CAPTURE_API_VERSION
    )
}

/// A niri display capture: only the attested wlroots screencopy, oriented by
/// the copied output's own transform. grim, ext-image-copy and the portal
/// are not tied to the attested compositor or orient differently, so niri
/// never falls back to them.
fn niri_display_capture(wanted: Option<&str>) -> anyhow::Result<niri::DisplayCapture> {
    // Read the transforms on both sides of the copy: a change in between
    // would orient the buffer with a transform it was not taken in.
    let before = niri::output_transforms()?;
    let (frame, output) = screencopy_output(wanted)?;
    let output = output.ok_or_else(|| {
        anyhow::anyhow!("niri capture needs the wl_output name (wl_output v4) of the copied output")
    })?;
    let transform = niri::output_transforms()?
        .get(&output)
        .copied()
        .ok_or_else(|| anyhow::anyhow!("niri reports no enabled output {output:?}"))?;
    if before.get(&output) != Some(&transform) {
        anyhow::bail!("the transform of niri output {output:?} changed during capture");
    }
    let pixels = orient(
        pixels(CapturedImage::Rgba(frame))?,
        transform,
        Backend::Niri,
    )?;
    Ok(niri::DisplayCapture {
        pixels,
        output,
        transform,
    })
}

/// Copy the window's own toplevel when niri offers that source. Otherwise
/// crop a settled display capture to a placed, unoverlapped window and scale
/// it to the window's logical size, the window-local coordinate frame input
/// uses. A window niri reports no place for refuses.
fn niri_window_capture(xid: u64, pid: Option<u32>) -> anyhow::Result<RgbaFrame> {
    // niri captures a toplevel directly once it ships
    // ext_foreign_toplevel_image_capture_source_manager_v1 (niri #4599,
    // merged for the release after 26.04). The toplevel identifier is the
    // IPC window id, so this is exact: it needs no window position, works
    // for tiled windows, and never changes focus.
    let size = niri::toplevel_capture_size(xid, pid)
        .map_err(|reason| surface_identity_unproven(xid, format!("niri: {reason}")))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    match ext_screencopy::screenshot_niri_toplevel(&xid.to_string(), deadline) {
        Ok(frame) => {
            tracing::debug!(
                "niri: captured window {xid} through ext-image-copy-capture toplevel source"
            );
            return match size {
                Some(size) => fit_window(frame, size, image::imageops::FilterType::Triangle),
                None => Ok(frame),
            };
        }
        Err(error) => {
            tracing::debug!("niri toplevel capture unavailable; using geometry: {error:#}");
        }
    }
    let (output, plan) = niri::capture_window(xid, pid, niri_display_capture)
        .map_err(|reason| surface_identity_unproven(xid, format!("niri: {reason}")))?;
    let pixels = plan.pixels;
    let crop = crop_to_rect(
        output,
        pixels.x,
        pixels.y,
        pixels.width,
        pixels.height,
        &format!("niri window {xid}"),
    )?;
    fit_window(
        crop,
        (plan.width, plan.height),
        image::imageops::FilterType::Triangle,
    )
}

/// Window-local coordinates are logical. A compositor may supply physical
/// pixels at a fractional scale. Resample once, before any image encoding.
pub(super) fn fit_window(
    frame: RgbaFrame,
    (width, height): (u32, u32),
    filter: image::imageops::FilterType,
) -> anyhow::Result<RgbaFrame> {
    if (width, height) == (frame.width, frame.height) {
        return Ok(frame);
    }
    shm::packed_len(width, height)?;
    let pixels = pixels(CapturedImage::Rgba(frame))?;
    Ok(rgba_frame(image::imageops::resize(
        &pixels, width, height, filter,
    )))
}

fn crop_to_rect(
    image: image::RgbaImage,
    rect_x: i32,
    rect_y: i32,
    rect_width: u32,
    rect_height: u32,
    label: &str,
) -> anyhow::Result<RgbaFrame> {
    let (image_width, image_height) = image.dimensions();
    let x = rect_x.max(0) as u32;
    let y = rect_y.max(0) as u32;
    if x >= image_width || y >= image_height {
        anyhow::bail!(
            "{label} origin ({x},{y}) is outside captured output {image_width}x{image_height}"
        );
    }
    let width = rect_width.min(image_width - x);
    let height = rect_height.min(image_height - y);
    if width == 0 || height == 0 {
        anyhow::bail!("{label} has empty capture geometry");
    }
    Ok(rgba_frame(if (width, height) == image.dimensions() {
        image
    } else {
        image::imageops::crop_imm(&image, x, y, width, height).to_image()
    }))
}

impl Backend {
    pub(crate) fn compose_display(self, frame: &DesktopFrame) -> anyhow::Result<CapturedImage> {
        let canvas = frame.compose(|output| match self {
            Self::Hyprland => hyprland::capture_output(&output.name),
            Self::Niri => Ok(niri_display_capture(Some(&output.name))?.pixels),
            Self::Umbriel => pixels(CapturedImage::Rgba(
                screencopy_output(Some(&output.name))?.0,
            )),
            _ => anyhow::bail!("{self:?} does not capture individual outputs"),
        })?;
        Ok(CapturedImage::Rgba(rgba_frame(canvas)))
    }

    pub(crate) fn capture_display(
        self,
    ) -> Outcome<(CapturedImage, crate::capture::DisplayCoverage)> {
        let image = match self {
            Self::Niri if niri::is_session() => niri_display_capture(None)
                .map(|c| CapturedImage::Rgba(rgba_frame(c.pixels)))
                .into(),
            Self::Hyprland if hyprland::is_session() => {
                Outcome::optional(hyprland::composite_desktop_capture().transpose())
            }
            Self::Gnome => Outcome::optional(
                checked_shell_helper_capture(
                    shell_helper::available(),
                    shell_helper::screenshot_display,
                )
                .transpose(),
            )
            .map(CapturedImage::Png),
            Self::KWin => kwin_workspace_capture(
                kwin_capture::may_be_session(),
                kwin_access::allowed,
                kwin_capture::capture_workspace,
            )
            .map_or(Outcome::NotApplicable, |frame| {
                Outcome::Done(CapturedImage::Rgba(frame))
            }),
            Self::Wlr | Self::Ext => {
                let frame = if self == Self::Wlr {
                    capture_output()
                } else {
                    ext_screencopy::capture_output().map(CapturedImage::Rgba)
                };
                match frame {
                    Ok(image) => orient_display(image).into(),
                    Err(error) => {
                        tracing::debug!(adapter=?self, %error, "output copy unavailable");
                        Outcome::NotApplicable
                    }
                }
            }
            Self::Portal => Outcome::optional(portal_screenshot::screenshot_via_portal())
                .map(CapturedImage::Png),
            Self::X11 => return crate::capture::screenshot_display_x11().into(),
            _ => Outcome::NotApplicable,
        };
        image.map(|image| (image, crate::capture::DisplayCoverage::Screen))
    }
}

/// Logical size of an output whose native mode is `mode` under wl_output
/// `transform`: quarter turns (odd transforms) swap the axes.
pub(crate) fn logical_output_size(mode: (u32, u32), transform: u32) -> (u32, u32) {
    if transform % 2 == 1 {
        (mode.1, mode.0)
    } else {
        mode
    }
}

/// Rotate physical output pixels into logical layout orientation. Nested
/// niri additionally supports pure horizontal and vertical flips.
fn orient(
    image: image::RgbaImage,
    transform: u32,
    backend: Backend,
) -> anyhow::Result<image::RgbaImage> {
    use image::imageops::*;
    Ok(match transform {
        0 => image,
        1 => rotate90(&image),
        2 => rotate180(&image),
        3 => rotate270(&image),
        4 if backend == Backend::Niri => flip_horizontal(&image),
        6 if backend == Backend::Niri => flip_vertical(&image),
        other if backend == Backend::Niri => {
            anyhow::bail!("niri output transform {other} is not supported for capture")
        }
        other => anyhow::bail!("flipped output transform {other} is not supported"),
    })
}

fn orient_display(image: CapturedImage) -> anyhow::Result<CapturedImage> {
    if !hyprland::is_session() {
        return Ok(image);
    }
    let transform = hyprland::single_output_transform()?;
    if transform == 0 {
        return Ok(image);
    }
    let image = orient(pixels(image)?, transform, Backend::Hyprland)?;
    Ok(CapturedImage::Rgba(rgba_frame(image)))
}

fn checked_shell_helper_capture(
    available: bool,
    capture: impl FnOnce() -> Option<Vec<u8>>,
) -> Option<anyhow::Result<Vec<u8>>> {
    available
        .then(|| capture().ok_or_else(|| anyhow::anyhow!("GNOME compositor helper capture failed")))
}

/// The KWin tier. It never runs past the operator's switch, which also keeps a
/// saved portal Deny: ScreenShot2 doesn't ask the portal, so skipping the switch
/// would capture a desktop the user refused. A failure falls through to the
/// tiers below.
fn kwin_workspace_capture<T>(
    may_be_kwin: bool,
    allowed: impl FnOnce() -> bool,
    capture: impl FnOnce() -> anyhow::Result<T>,
) -> Option<T> {
    if !may_be_kwin || !allowed() {
        return None;
    }
    capture()
        .inspect_err(|e| tracing::debug!("KWin workspace capture unavailable: {e:#}"))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::super::identity::remember_listed_windows;
    use super::*;
    use crate::x11::WindowInfo;

    #[test]
    fn unproven_wayland_geometry_fails_closed_before_capture() {
        let display_called = std::cell::Cell::new(false);
        let error = crop_attested_window(
            0x2962,
            |xid| {
                Err(surface_identity_unproven(
                    xid,
                    "fixture surface is off-workspace",
                ))
            },
            || {
                display_called.set(true);
                Ok(CapturedImage::Png(vec![9, 9, 9]))
            },
        )
        .expect_err("Wayland output pixels cannot prove a window surface");

        assert!(is_surface_identity_unproven(&error));
        assert!(error.to_string().contains("window 10594"));
        assert!(!display_called.get());
    }

    #[test]
    fn gnome_window_capture_refuses_helpers_below_api_9() {
        for (api, loaded) in [
            (Some(8), "the loaded GNOME helper is API 8;"),
            (
                None,
                "the loaded GNOME helper did not report its API version;",
            ),
        ] {
            let error =
                gnome_window_capture(0x2962, shell_helper::WindowCapture::HelperTooOld { api })
                    .expect("an older helper must not fall through to another route")
                    .expect_err("an older helper has no per-window capture");
            assert!(is_surface_identity_unproven(&error));
            let message = error.to_string();
            assert!(message.contains(loaded), "{message}");
            assert!(message.contains("needs API 9 or newer"), "{message}");
            assert!(
                message.contains("Re-run the Cua Driver installer, then log out and back in"),
                "{message}"
            );
        }
        let refused = gnome_window_capture(0x2962, shell_helper::WindowCapture::Unavailable)
            .expect("a refused capture must not fall through to another route")
            .expect_err("a refused capture has no image");
        assert!(is_surface_identity_unproven(&refused));
        assert_eq!(
            gnome_window_capture(0x2962, shell_helper::WindowCapture::Png(vec![1]))
                .map(Result::unwrap),
            Some(vec![1])
        );
        assert!(gnome_window_capture(0x2962, shell_helper::WindowCapture::NoHelper).is_none());
    }

    #[test]
    fn compositor_attested_visible_wayland_surface_keeps_window_capture() {
        let source = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            8,
            6,
            image::Rgba([20, 40, 60, 255]),
        ));
        let mut encoded = std::io::Cursor::new(Vec::new());
        source
            .write_to(&mut encoded, image::ImageFormat::Png)
            .expect("encode fixture PNG");
        let cropped = crop_attested_window(
            42,
            |_| {
                Ok(WaylandWindowCrop {
                    x: 2,
                    y: 1,
                    width: 3,
                    height: 4,
                })
            },
            || Ok(CapturedImage::Png(encoded.into_inner())),
        )
        .expect("visible compositor-attested Wayland surface should capture");
        assert_eq!((cropped.width, cropped.height), (3, 4));
        assert_eq!(cropped.rgba, [20, 40, 60, 255].repeat(12));
    }

    #[test]
    fn ext_toplevel_window_capture_returns_the_toplevel_copy_without_a_crop() {
        let frame = RgbaFrame {
            width: 1,
            height: 1,
            rgba: vec![7; 4],
        };
        let Outcome::Done(bytes) = ext_toplevel_window(0xF000_0000, Some(Ok(frame.clone()))) else {
            panic!("an ext-listed window should capture through its toplevel source");
        };
        assert_eq!(bytes, frame);
        assert!(
            matches!(ext_toplevel_window(0x2962, None), Outcome::NotApplicable),
            "a window not listed through ext-foreign-toplevel-list takes the next route"
        );
    }

    #[test]
    fn refused_ext_toplevel_copy_fails_closed_naming_the_cause() {
        let Outcome::Refused(error) = ext_toplevel_window(
            0xF000_0000,
            Some(Err(anyhow::anyhow!(
                "compositor does not expose \
                 ext_foreign_toplevel_image_capture_source_manager_v1"
            ))),
        ) else {
            panic!("a refused toplevel copy must not fall back to a crop");
        };

        assert!(is_surface_identity_unproven(&error));
        assert_eq!(
            error.to_string(),
            "surface_identity_unproven: Wayland capture cannot prove pixels belong to window \
             4026531840: ext toplevel capture: compositor does not expose \
             ext_foreign_toplevel_image_capture_source_manager_v1"
        );
    }

    #[test]
    fn ext_toplevel_capture_refuses_unproven_and_mismatched_pid() {
        let id = ext_toplevel::test_register_identifier("opaque-9668-ownership");
        let self_pid = std::process::id();

        // Unattributed toplevel: requesting capture with any explicit PID fails closed.
        let Outcome::Refused(unknown) =
            ext_toplevel_window(id, ext_toplevel_capture(id, Some(self_pid)))
        else {
            panic!("unattributed ext toplevel capture must fail closed");
        };
        assert!(is_surface_identity_unproven(&unknown), "{unknown}");
        assert!(unknown.to_string().contains("cannot verify"), "{unknown}");

        // Record self_pid as the live owner; a different PID must still be refused.
        remember_listed_windows(
            &[WindowInfo {
                xid: id,
                pid: Some(self_pid),
                app_name: "com.system76.CosmicTerm".into(),
                title: "Terminal".into(),
                is_on_screen: true,
                z_index: None,
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            }],
            None,
        );
        let Outcome::Refused(wrong) =
            ext_toplevel_window(id, ext_toplevel_capture(id, Some(u32::MAX - 3)))
        else {
            panic!("mismatched PID ext toplevel capture must fail closed");
        };
        assert!(is_surface_identity_unproven(&wrong), "{wrong}");
        assert!(wrong.to_string().contains("belongs to pid"), "{wrong}");
    }

    #[test]
    fn shell_helper_capture_failure_is_terminal() {
        let result = checked_shell_helper_capture(true, || None)
            .expect("available helper must produce a terminal result");
        assert_eq!(
            result.unwrap_err().to_string(),
            "GNOME compositor helper capture failed"
        );
    }

    #[test]
    fn kwin_desktop_capture_runs_only_on_kwin_with_the_switch_on() {
        let unasked = || -> bool { panic!("the switch is not read") };
        let uncaptured = || -> anyhow::Result<Vec<u8>> { panic!("KWin is not asked") };
        assert_eq!(kwin_workspace_capture(false, unasked, uncaptured), None);
        // Off, or on with a saved portal Deny: the portal tier decides.
        assert_eq!(kwin_workspace_capture(true, || false, uncaptured), None);
        let shot = || Ok(b"kwin".to_vec());
        assert_eq!(
            kwin_workspace_capture(true, || true, shot),
            Some(b"kwin".to_vec())
        );
        // A KWin that refuses leaves the rest of the cascade to run.
        let refused = || -> anyhow::Result<Vec<u8>> { anyhow::bail!("not authorized") };
        assert_eq!(kwin_workspace_capture(true, || true, refused), None);
    }

    #[test]
    fn unavailable_shell_helper_does_not_attempt_capture() {
        let called = std::cell::Cell::new(false);
        let result = checked_shell_helper_capture(false, || {
            called.set(true);
            Some(vec![1, 2, 3])
        });
        assert!(result.is_none());
        assert!(!called.get());
    }

    /// Run the display routes' portal-then-X11 tail with a portal request
    /// that resolves to `outcome`, reporting whether X11 was captured. The
    /// refusal contract is owned by `tests/portal_screenshot_cascade.rs`,
    /// which drives the public capture path against a portal on D-Bus.
    fn portal_tail(
        outcome: Result<String, portal_screenshot::RequestError>,
    ) -> (anyhow::Result<Vec<u8>>, bool) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let x11_called = std::cell::Cell::new(false);
        let mut outcome = Some(outcome);
        let result = crate::routes::first_route(
            "display capture",
            &[Backend::Portal, Backend::X11],
            |route| match route {
                Backend::Portal => Outcome::optional({
                    rt.block_on(portal_screenshot::request_outcome(
                        async { outcome.take().expect("one portal request") },
                        portal_screenshot::SCREENSHOT_TIMEOUT,
                    ))
                }),
                Backend::X11 => {
                    x11_called.set(true);
                    Outcome::Done(b"x11-root".to_vec())
                }
                other => panic!("{other:?} is not in the tail"),
            },
        );
        (result, x11_called.get())
    }

    #[test]
    fn portal_unavailable_falls_through_to_x11() {
        for unavailable in [
            ashpd::Error::NoResponse.into(),
            portal_screenshot::RequestError::Connect(anyhow::anyhow!("session bus unreachable")),
        ] {
            let (result, x11_called) = portal_tail(Err(unavailable));
            assert_eq!(result.unwrap(), b"x11-root");
            assert!(x11_called);
        }
    }

    #[test]
    fn logical_output_size_swaps_axes_for_quarter_turns() {
        assert_eq!(logical_output_size((2560, 1080), 0), (2560, 1080));
        assert_eq!(logical_output_size((2560, 1080), 1), (1080, 2560));
        assert_eq!(logical_output_size((2560, 1080), 2), (2560, 1080));
        assert_eq!(logical_output_size((2560, 1080), 3), (1080, 2560));
        assert_eq!(logical_output_size((2560, 1080), 5), (1080, 2560));
    }

    #[test]
    fn capture_rotation_follows_the_output_transform() {
        let red = image::Rgba([255, 0, 0, 255]);
        let blue = image::Rgba([0, 0, 255, 255]);
        let img = image::RgbaImage::from_fn(2, 1, |x, _| if x == 0 { red } else { blue });
        let rotate = |transform| orient(img.clone(), transform, Backend::Hyprland);
        assert_eq!(rotate(0).unwrap(), img);
        let quarter = rotate(1).unwrap();
        assert_eq!(quarter.dimensions(), (1, 2));
        assert_eq!(
            (*quarter.get_pixel(0, 0), *quarter.get_pixel(0, 1)),
            (red, blue)
        );
        let half = rotate(2).unwrap();
        assert_eq!((*half.get_pixel(0, 0), *half.get_pixel(1, 0)), (blue, red));
        let three = rotate(3).unwrap();
        assert_eq!(three.dimensions(), (1, 2));
        assert_eq!(
            (*three.get_pixel(0, 0), *three.get_pixel(0, 1)),
            (blue, red)
        );
        assert!(rotate(5).is_err());
    }

    #[test]
    fn niri_capture_undoes_flipped_output_transforms() {
        // Native frame: red above blue, as a nested niri's Flipped180 winit
        // output delivers an upright window with red at its top.
        let mut img = image::RgbaImage::new(2, 2);
        let (red, blue) = (image::Rgba([255, 0, 0, 255]), image::Rgba([0, 0, 255, 255]));
        img.put_pixel(0, 0, red);
        img.put_pixel(1, 1, blue);
        let flip = |transform| orient(img.clone(), transform, Backend::Niri);
        let flipped180 = flip(6).unwrap();
        assert_eq!(
            (*flipped180.get_pixel(0, 1), *flipped180.get_pixel(1, 0)),
            (red, blue)
        );
        let flipped = flip(4).unwrap();
        assert_eq!(
            (*flipped.get_pixel(1, 0), *flipped.get_pixel(0, 1)),
            (red, blue)
        );
        assert_eq!(flip(0).unwrap(), img);
        assert_eq!(
            flip(5).unwrap_err().to_string(),
            "niri output transform 5 is not supported for capture"
        );
    }
}

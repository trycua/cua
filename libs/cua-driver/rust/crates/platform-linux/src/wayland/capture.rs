// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window, output and display screenshots: which route may read a surface, and
//! how its pixels are identified before they are returned.

use super::compositor::{ask, owner};
use super::connection::{attested, dispatch_until, sync_by, wayland_connection, State};
use super::frame::DesktopFrame;
use super::geometry::rotate;
use super::shm;
use crate::capture::{pixels, rgba_frame};
use crate::routes::{Backend, Outcome, PREVIEW_ROUTES};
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
pub(super) fn screencopy_output(
    wanted: Option<&str>,
) -> anyhow::Result<(RgbaFrame, Option<String>)> {
    // The whole copy, connection included, waits at most this long.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    // On an attested connection every round trip is bounded by it as well, so
    // a stalled compositor ends the capture instead of hanging it.
    let attested = attested();
    let bounded = attested.map(|_| deadline);
    let conn = wayland_connection(attested)?;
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

/// A capture refused because the compositor keeps only a stale image.
#[derive(Debug, thiserror::Error)]
#[error("The KWin window is minimized and its last image may be stale.")]
pub(crate) struct WindowMinimized;

pub fn is_surface_identity_unproven(error: &anyhow::Error) -> bool {
    error.downcast_ref::<SurfaceIdentityUnproven>().is_some()
}

pub(super) fn surface_identity_unproven(
    window_id: u64,
    reason: impl Into<std::borrow::Cow<'static, str>>,
) -> anyhow::Error {
    SurfaceIdentityUnproven {
        window_id,
        reason: reason.into(),
    }
    .into()
}

/// The compositor's own copy of one listed toplevel. No crop is needed, and
/// a refused copy must not fall back to output pixels.
pub(super) fn exact_toplevel(
    xid: u64,
    capture: anyhow::Result<RgbaFrame>,
) -> Outcome<CapturedImage> {
    capture
        .map(CapturedImage::Rgba)
        .map_err(|error| surface_identity_unproven(xid, format!("ext toplevel capture: {error:#}")))
        .into()
}

/// A generic copy of the first output as the desktop image. A failed copy
/// leaves the next route its turn.
pub(super) fn oriented_output(copy: anyhow::Result<CapturedImage>) -> Outcome<CapturedImage> {
    let image = match copy {
        Ok(image) => image,
        Err(error) => {
            tracing::debug!(%error, "output copy unavailable");
            return Outcome::NotApplicable;
        }
    };
    let transform = || owner().map_or(Ok(0), |owner| owner.display_transform());
    transform()
        .and_then(|transform| {
            if transform == 0 {
                return Ok(image);
            }
            let image = rotate(pixels(image)?, transform)?;
            Ok(CapturedImage::Rgba(rgba_frame(image)))
        })
        .into()
}

/// Window `id` scaled down by the compositor, with its logical size, `None`
/// when no compositor here offers that.
pub(crate) fn preview_window(id: u64, pid: u32, max_dimension: u32) -> Option<(Vec<u8>, u32, u32)> {
    match ask(&PREVIEW_ROUTES, |compositor| {
        compositor.preview_window(id, pid, max_dimension)
    }) {
        Outcome::Done(preview) => Some(preview),
        _ => None,
    }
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
        match self.compositor() {
            Some(compositor) => compositor
                .capture_window(xid, pid)
                .map(|image| (image, None)),
            None => crate::capture::screenshot_window_image_with_overlay_report(xid)
                .map(|(image, report)| (image, Some(report)))
                .into(),
        }
    }

    pub(crate) fn compose_display(self, frame: &DesktopFrame) -> anyhow::Result<CapturedImage> {
        let canvas = frame.compose(|output| {
            self.compositor()
                .map_or(Outcome::NotApplicable, |compositor| {
                    compositor.capture_output(&output.name)
                })
                .unwrap_or_refuse(|| {
                    anyhow::anyhow!("{self:?} does not capture individual outputs")
                })
        })?;
        Ok(CapturedImage::Rgba(rgba_frame(canvas)))
    }

    pub(crate) fn capture_display(
        self,
    ) -> Outcome<(CapturedImage, crate::capture::DisplayCoverage)> {
        match self.compositor() {
            Some(compositor) => compositor
                .capture_display()
                .map(|image| (image, crate::capture::DisplayCoverage::Screen)),
            None => crate::capture::screenshot_display_x11().into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::portal_screenshot;
    use super::*;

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
}

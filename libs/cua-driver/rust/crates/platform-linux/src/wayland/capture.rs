// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window, output and display screenshots: which route may read a surface, and
//! how its pixels are identified before they are returned.

use super::compositor::{ask, owner};
use super::connection::{attested, exposed, wayland_connection, Client, State};
use super::frame::DesktopFrame;
use super::geometry::orient;
use super::shm;
use crate::capture::{pixels, rgba_frame};
use crate::routes::{Backend, Outcome, PREVIEW_ROUTES};
use cua_driver_core::image_utils::RgbaFrame;
use cua_driver_core::os::RawCapture;

// ── Capture (native screencopy + grim fallback) ──────────────────────────────

/// Capture the first output through wlroots. Some compositors only expose
/// an output to grim, which already returns encoded bytes.
pub(super) fn capture_output() -> anyhow::Result<RgbaFrame> {
    match screencopy_output(None) {
        Ok(copy) => Ok(copy.frame),
        Err(e) => {
            tracing::warn!("native screencopy failed, falling back to grim: {e}");
            capture_via_grim(None)
        }
    }
}

/// Keep the selected connector fixed if screencopy needs the grim fallback.
fn capture_via_grim(name: Option<&str>) -> anyhow::Result<RgbaFrame> {
    let mut command = std::process::Command::new("grim");
    command.args(["-t", "png"]);
    if let Some(output) = name {
        command.args(["-l", "0", "-o", output]);
    }
    let out = command.arg("-").output()?;
    if !out.status.success() {
        anyhow::bail!("grim failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    if out.stdout.is_empty() {
        anyhow::bail!("grim produced no output");
    }
    RgbaFrame::from_png(&out.stdout)
}

pub(super) fn grim_output(name: &str) -> anyhow::Result<image::RgbaImage> {
    pixels(capture_via_grim(Some(name))?)
}

pub(super) struct OutputCopy {
    pub frame: RgbaFrame,
    pub name: Option<String>,
    pub transform: u32,
}

/// Copy the named output, or the first one advertised by the compositor.
pub(super) fn screencopy_output(wanted: Option<&str>) -> anyhow::Result<OutputCopy> {
    // The whole copy, connection included, waits at most this long.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    // On an attested connection every round trip is bounded by it as well, so
    // a stalled compositor ends the capture instead of hanging it.
    let attested = attested();
    let bounded = attested.map(|_| deadline);
    let mut client = Client::open(wayland_connection(attested)?, State::default(), bounded)?;
    client.roundtrip(bounded)?; // outputs report their Mode

    let qh = client.qh();
    // Before wl_output v4 the connector name came from xdg-output.
    let outputs = &mut client.state.outputs;
    if wanted.is_some()
        && outputs.all.iter().any(|o| o.rect.name.is_empty())
        && outputs.ask_logical(&qh).is_some()
    {
        client.roundtrip(bounded)?;
    }
    let state = &client.state;
    let manager = exposed(&state.scrcopy_manager)?;
    let shm = exposed(&state.shm)?;
    let output = state
        .outputs
        .all
        .iter()
        .find(|output| wanted.is_none_or(|name| output.rect.name == name))
        .ok_or_else(|| anyhow::anyhow!("compositor exposed no matching wl_output {wanted:?}"))?
        .object
        .clone();

    let frame = manager.capture_output(0, &output, &qh, ());
    // Drain Buffer / Flags events; spin until Ready or Failed (or timeout).
    client.dispatch_until("screencopy buffer", deadline, |s| {
        s.capture.failed || s.capture.ready || s.capture.buffer.is_some()
    })?;
    let copy = &client.state.capture;
    let params = copy
        .buffer
        .filter(|_| !copy.failed && !copy.ready)
        .ok_or_else(|| anyhow::anyhow!("screencopy failed before buffer negotiation"))?;
    let buffer = shm::Buffer::create(&shm, &qh, params)?;
    frame.copy(&buffer.object);
    client.dispatch_until("screencopy frame", deadline, |s| {
        s.capture.failed || s.capture.ready
    })?;
    frame.destroy();
    let state = client.state;
    if state.capture.failed {
        anyhow::bail!("compositor signalled screencopy failure");
    }
    let frame = buffer.read(state.capture.y_invert)?.into_rgba()?;
    let output = state
        .outputs
        .all
        .into_iter()
        .find(|entry| entry.object == output)
        .ok_or_else(|| anyhow::anyhow!("the selected wl_output disappeared during capture"))?;
    Ok(OutputCopy {
        frame,
        name: (!output.rect.name.is_empty()).then_some(output.rect.name),
        transform: output.rect.transform,
    })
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
pub(super) fn exact_toplevel(xid: u64, capture: anyhow::Result<RgbaFrame>) -> Outcome<RgbaFrame> {
    capture
        .map_err(|error| surface_identity_unproven(xid, format!("ext toplevel capture: {error:#}")))
        .into()
}

/// A generic copy of the first output as the desktop image. A failed copy
/// leaves the next route its turn.
pub(super) fn oriented_output(copy: anyhow::Result<RgbaFrame>) -> Outcome<RgbaFrame> {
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
            let image = orient(pixels(image)?, transform)?;
            Ok(rgba_frame(image))
        })
        .into()
}

/// Window `id` scaled down by the compositor, with its logical size, `None`
/// when no compositor here offers that.
pub(crate) fn preview_window(id: u64, pid: u32, max_dimension: u32) -> Option<RawCapture> {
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
        RawCapture,
        Option<cursor_overlay::capture_exclusion::AgentOverlayCapture>,
    )> {
        match self.compositor() {
            Some(compositor) => compositor
                .capture_window_pixels(xid, pid)
                .map(|capture| (capture, None)),
            None => crate::capture::screenshot_window_image_with_overlay_report(xid)
                .and_then(|(image, report)| Ok((RawCapture::whole(image)?, Some(report))))
                .into(),
        }
    }

    pub(crate) fn compose_display(self, frame: &DesktopFrame) -> anyhow::Result<RgbaFrame> {
        let canvas = frame.compose(|output| {
            self.compositor()
                .map_or(Outcome::NotApplicable, |compositor| {
                    compositor.capture_output(&output.name)
                })
                .unwrap_or_refuse(|| {
                    anyhow::anyhow!("{self:?} does not capture individual outputs")
                })
        })?;
        Ok(rgba_frame(canvas))
    }

    pub(crate) fn capture_display(self) -> Outcome<(RgbaFrame, crate::capture::DisplayCoverage)> {
        match self.compositor() {
            Some(compositor) => compositor
                .capture_display()
                .map(|image| (image, compositor.display_coverage())),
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

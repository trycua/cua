// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Screenshots of the first output, and the refusal of pixels no protocol can
//! tie to a window.

use super::connection::{dispatch_until, State};
use super::geometry::rotate;
use super::{ext_screencopy, shm};
use crate::capture::{pixels, rgba_frame};
use cua_driver_core::image_utils::CapturedImage;
use wayland_client::Connection;

// ── Capture (native screencopy + grim fallback) ──────────────────────────────

/// Capture the first output over wlr-screencopy, then `grim` for compositors
/// that hide it from us, then ext-image-copy-capture.
pub(super) fn capture_output() -> anyhow::Result<CapturedImage> {
    let mut name = None;
    let error = match screencopy_output(&mut name) {
        Ok(image) => return Ok(image),
        Err(error) => error,
    };
    tracing::debug!(%error, "native screencopy failed, falling back to grim");
    match capture_via_grim(name.as_deref()) {
        Ok(png) => return Ok(CapturedImage::Png(png)),
        Err(error) => tracing::debug!(%error, "grim failed, falling back to ext capture"),
    }
    ext_screencopy::capture_output().map(CapturedImage::Rgba)
}

/// Shell out to `grim -t png -`, the wlroots reference screenshot tool, for
/// the output `name`.
fn capture_via_grim(name: Option<&str>) -> anyhow::Result<Vec<u8>> {
    let mut grim = std::process::Command::new("grim");
    if let Some(name) = name {
        grim.args(["-o", name]);
    }
    let out = grim.args(["-t", "png", "-"]).output()?;
    if !out.status.success() {
        anyhow::bail!("grim failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    if out.stdout.is_empty() {
        anyhow::bail!("grim produced no output");
    }
    Ok(out.stdout)
}

/// Copy the first output advertised by the compositor, upright, and note its
/// name once it is known.
fn screencopy_output(name: &mut Option<String>) -> anyhow::Result<CapturedImage> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let mut state = State::default();
    queue.roundtrip(&mut state)?;
    queue.roundtrip(&mut state)?; // outputs report their Mode
    name.clone_from(&state.output_name);

    let manager = state
        .scrcopy_manager
        .clone()
        .ok_or_else(|| anyhow::anyhow!("compositor does not expose zwlr_screencopy_manager_v1"))?;
    let shm = state
        .shm
        .clone()
        .ok_or_else(|| anyhow::anyhow!("compositor does not expose wl_shm"))?;
    let output = state
        .output
        .clone()
        .ok_or_else(|| anyhow::anyhow!("compositor exposed no wl_output to capture"))?;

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
    let image = CapturedImage::Rgba(buffer.read(state.capture.y_invert)?.into_rgba()?);
    if state.output_transform == 0 {
        return Ok(image);
    }
    // Screencopy returns the panel's own orientation.
    let upright = rotate(pixels(image)?, state.output_transform)?;
    Ok(CapturedImage::Rgba(rgba_frame(upright)))
}

/// A Wayland output's pixels cannot prove which surface supplied them, so a
/// window is never cropped out of one.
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

#[cfg(test)]
mod tests {
    use super::super::portal_screenshot;
    use crate::routes::{Backend, Outcome};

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

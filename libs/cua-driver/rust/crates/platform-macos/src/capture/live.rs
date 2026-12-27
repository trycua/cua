// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! ScreenCaptureKit pulse source for the selected window only. Neither a
//! callback nor this worker can deliver pixels or grant an action token.
//! Keep native start/stop, both blocking, off the async runtime.

use super::{active_displays, bounded, sck_window, window_plan, SCK_GATE};
use crate::capture_consent::window_stream_consented;
use crate::windows::{describe_window, WindowDescription};
use anyhow::{ensure, Context, Result};
use cua_driver_core::desktop_state::Repaint;
use screencapturekit::cm::SCFrameStatus;
use screencapturekit::prelude::{
    CMSampleBuffer, CMSampleBufferExt, CMTime, ErrorHandler, SCStream, SCStreamConfiguration,
    SCStreamOutputType,
};
use std::sync::{mpsc, Once};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

pub struct Surface(SCStream);

impl Surface {
    pub const NAME: &'static str = "ScreenCaptureKit";
    pub const PERIOD: Duration = Duration::from_secs(1);

    pub fn tick(&mut self) -> bool {
        crate::permissions::status::screen_recording_granted()
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        let _ = self.0.stop_capture();
    }
}

pub fn subscribe(
    pid: u32,
    window: u64,
    paint: Repaint,
    stop: mpsc::SyncSender<()>,
    ready: &oneshot::Sender<()>,
) -> Result<Surface> {
    let window = u32::try_from(window)?;
    objc2::rc::autoreleasepool(|_| start(pid, window, paint, stop, ready)).map(Surface)
}

fn owned(window: u32, pid: u32) -> Result<WindowDescription> {
    let described = describe_window(window).context("the window is gone")?;
    ensure!(
        u32::try_from(described.pid) == Ok(pid),
        "window owner changed"
    );
    Ok(described)
}

/// Whether macOS lets this process capture `window` right now, shown by a
/// small picture of it.
fn preview_works(window: &WindowDescription) -> bool {
    let window = window.clone();
    let deadline = Instant::now() + super::DEFAULT_WINDOW_CAPTURE_TIMEOUT;
    bounded(&SCK_GATE, "ScreenCaptureKit", deadline, move |given_up| {
        sck_window(window, WATCH_EDGE, given_up)
    })
    .is_ok()
}

fn start(
    pid: u32,
    window: u32,
    paint: Repaint,
    stop: mpsc::SyncSender<()>,
    ready: &oneshot::Sender<()>,
) -> Result<SCStream> {
    ensure!(
        crate::permissions::status::screen_recording_granted(),
        "window stream needs Screen Recording permission"
    );
    let described = owned(window, pid)?;
    ensure!(
        window_stream_consented(|| preview_works(&described)),
        "window stream needs direct capture consent"
    );
    let plan = window_plan(&described, &active_displays(), false)?
        .context("the window changed while the stream was prepared")?;
    // A small surface is sufficient. The ordinary SDK still takes the
    // full target image at the requested size after each coalesced repaint.
    let (w, h) = watch_size(described.bounds.width, described.bounds.height)?;
    let config = SCStreamConfiguration::new()
        .with_width(w)
        .with_height(h)
        .with_queue_depth(3)
        .with_minimum_frame_interval(&CMTime::new(1, 30))
        .with_shows_cursor(false)
        .with_captures_audio(false)
        .with_captures_microphone(false);
    let failed = stop.clone();
    let mut stream = SCStream::new_with_delegate(
        &plan.filter,
        &config,
        ErrorHandler::new(move |_| {
            let _ = failed.try_send(());
        }),
    );
    let first = Once::new();
    stream
        .add_output_handler(
            move |sample: CMSampleBuffer, _: SCStreamOutputType| {
                // A static window can send a single Started image followed
                // by Idle markers. A status alone is never proof of pixels.
                let status = super::frame_status(&sample);
                let content = status.is_some_and(SCFrameStatus::has_content)
                    && sample.is_data_ready()
                    && sample.image_buffer().is_some();
                first.call_once(|| {
                    if !content {
                        eprintln!("cua-driver live: ScreenCaptureKit first sample has no usable image ({status:?})");
                    }
                });
                if content {
                    paint.publish();
                } else if matches!(
                    status,
                    Some(SCFrameStatus::Stopped | SCFrameStatus::Suspended | SCFrameStatus::Blank)
                ) {
                    let _ = stop.try_send(());
                }
            },
            SCStreamOutputType::Screen,
        )
        .context("window stream handler refused")?;
    ensure!(
        !ready.is_closed() && super::same_surface(&described, &owned(window, pid)?),
        "window subscription expired"
    );
    stream
        .start_capture()
        .map_err(|e| anyhow::anyhow!("window stream start failed: {e}"))?;
    Ok(stream)
}

/// Long edge of the stream, in pixels.
const WATCH_EDGE: u32 = 320;

fn watch_size(width: f64, height: f64) -> Result<(u32, u32)> {
    ensure!(
        width.is_finite() && height.is_finite() && width >= 1. && height >= 1.,
        "invalid window bounds"
    );
    let scale = (f64::from(WATCH_EDGE) / width.max(height)).min(1.0);
    let dimension = |n: f64| (n * scale).round().max(1.) as u32;
    Ok((dimension(width), dimension(height)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscription_surface_is_bounded_and_preserves_aspect() {
        assert_eq!(watch_size(2560., 1440.).unwrap(), (320, 180));
        assert_eq!(watch_size(100., 400.).unwrap(), (80, 320));
        assert_eq!(watch_size(240., 100.).unwrap(), (240, 100));
        assert_eq!(
            watch_size(f64::NAN, 0.).unwrap_err().to_string(),
            "invalid window bounds"
        );
    }
}

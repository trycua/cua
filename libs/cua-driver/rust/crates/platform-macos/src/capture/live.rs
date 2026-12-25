// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! ScreenCaptureKit pulse source for the selected window only. Neither a
//! callback nor this worker can deliver pixels or grant an action token.
//! Keep native start/stop, both blocking, off the async runtime.

use super::{
    build_window_capture_plan, current_window_capture_identity, evict_window_capture_plan,
    lock_window_plan_cache, WindowCaptureMode,
};
use crate::capture_consent::window_stream_consented;
use anyhow::{ensure, Context, Result};
use cua_driver_core::desktop_state::Repaint;
use screencapturekit::cm::SCFrameStatus;
use screencapturekit::prelude::{
    CMSampleBuffer, CMSampleBufferExt, CMTime, ErrorHandler, SCStream, SCStreamConfiguration,
    SCStreamOutputType,
};
use std::sync::{atomic::Ordering, mpsc, Arc, Once};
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

fn has_verified_preview(window: u32, pid: i32) -> bool {
    let mode = WindowCaptureMode::Snapshot;
    let Ok(identity) = current_window_capture_identity(window, mode) else {
        return false;
    };
    identity.pid == pid
        && lock_window_plan_cache()
            .get_cloned_at(&(window, mode), Instant::now())
            .is_some_and(|plan| {
                plan.identity == identity && plan.verified_snapshot.load(Ordering::Relaxed)
            })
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
    let mode = WindowCaptureMode::LiveStream;
    let identity = current_window_capture_identity(window, mode)?;
    ensure!(identity.pid == i32::try_from(pid)?, "window owner changed");
    let consented = || window_stream_consented(|| has_verified_preview(window, identity.pid));
    ensure!(consented(), "window stream needs direct capture consent");
    let cached = lock_window_plan_cache().get_cloned_at(&(window, mode), Instant::now());
    let plan = match cached {
        Some(plan) if plan.identity == identity => plan,
        stale => {
            if let Some(stale) = stale {
                evict_window_capture_plan(window, mode, &stale);
            }
            let built = build_window_capture_plan(window, identity)?;
            lock_window_plan_cache().insert_at((window, mode), Arc::clone(&built), Instant::now());
            built
        }
    };
    ensure!(
        !plan.uses_display_crop,
        "live window stream requires desktopIndependentWindow filter"
    );
    // A small surface is sufficient. The ordinary SDK still takes the
    // full target image at the requested size after each coalesced repaint.
    let (w, h) = watch_size(
        f64::from_bits(identity.width),
        f64::from_bits(identity.height),
    )?;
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
    // Building the filter can outlast the preview that allowed this stream.
    ensure!(
        consented(),
        "window preview expired before the stream started"
    );
    // Last, because the consent read can block for up to a second.
    ensure!(
        !ready.is_closed() && current_window_capture_identity(window, mode)? == identity,
        "window subscription expired"
    );
    stream
        .start_capture()
        .map_err(|e| anyhow::anyhow!("window stream start failed: {e}"))?;
    Ok(stream)
}

fn watch_size(width: f64, height: f64) -> Result<(u32, u32)> {
    ensure!(
        width.is_finite() && height.is_finite() && width >= 1. && height >= 1.,
        "invalid window bounds"
    );
    let scale = (320.0 / width.max(height)).min(1.0);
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

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! ScreenCaptureKit pulse source for the selected window only. Neither a
//! callback nor this worker can deliver pixels or grant an action token.
//! Keep native start/stop, both blocking, off the async runtime.

use super::{build_window_capture_plan, current_window_capture_identity, lock_window_plan_cache};
use anyhow::{ensure, Context, Result};
use screencapturekit::cm::SCFrameStatus;
use screencapturekit::prelude::{
    CMSampleBuffer, CMSampleBufferExt, CMTime, ErrorHandler, SCStream, SCStreamConfiguration,
    SCStreamOutputType,
};
use std::sync::{mpsc, Mutex, Once};
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, watch};

/// The windows this process's own window streams are watching, as
/// `(registration, pid, window)`.
///
/// While a window-sharing stream runs, macOS attaches an indicator window to
/// the captured app. WindowServer creates it before the theme-widget service
/// draws the control inside it, and for that gap `list_windows` cannot tell it
/// from an ordinary app window by that control alone. The driver knows it
/// caused the indicator, so it can say which app to expect one on.
static OWN_STREAMS: Mutex<Vec<(u64, i32, u32)>> = Mutex::new(Vec::new());

/// `(pid, window)` of every window stream this process currently holds.
pub(crate) fn own_streams() -> Vec<(i32, u32)> {
    OWN_STREAMS
        .lock()
        .map(|streams| {
            streams
                .iter()
                .map(|&(_, pid, window)| (pid, window))
                .collect()
        })
        .unwrap_or_default()
}

/// Removes its entry from [`OWN_STREAMS`] when the stream is dropped.
struct Registration(u64);

impl Registration {
    fn new(pid: u32, window: u32) -> Option<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let pid = i32::try_from(pid).ok()?;
        OWN_STREAMS.lock().ok()?.push((id, pid, window));
        Some(Self(id))
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Ok(mut streams) = OWN_STREAMS.lock() {
            streams.retain(|&(id, ..)| id != self.0);
        }
    }
}

pub struct Surface {
    stream: SCStream,
    // Held for its Drop: the entry leaves `OWN_STREAMS` after the stream stops.
    _registration: Option<Registration>,
}

impl Surface {
    pub const NAME: &'static str = "ScreenCaptureKit";
    pub const PERIOD: Duration = Duration::from_secs(1);

    pub fn tick(&mut self) -> bool {
        crate::permissions::status::screen_recording_granted()
            && crate::capture_consent::direct_capture_consented()
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        let _ = self.stream.stop_capture();
    }
}

pub fn subscribe(
    pid: u32,
    window: u64,
    paint: watch::Sender<u64>,
    stop: mpsc::SyncSender<()>,
    ready: &oneshot::Sender<()>,
) -> Result<Surface> {
    let window = u32::try_from(window)?;
    let stream = objc2::rc::autoreleasepool(|_| start(pid, window, paint, stop, ready))?;
    Ok(Surface {
        stream,
        _registration: Registration::new(pid, window),
    })
}

fn start(
    pid: u32,
    window: u32,
    paint: watch::Sender<u64>,
    stop: mpsc::SyncSender<()>,
    ready: &oneshot::Sender<()>,
) -> Result<SCStream> {
    ensure!(
        crate::permissions::status::screen_recording_granted(),
        "window stream needs Screen Recording permission"
    );
    ensure!(
        crate::capture_consent::direct_capture_consented(),
        "window stream needs direct capture consent"
    );
    let identity = current_window_capture_identity(window)?;
    ensure!(identity.pid == i32::try_from(pid)?, "window owner changed");
    let cached = lock_window_plan_cache().get_cloned_at(&window, Instant::now());
    let plan = match cached.filter(|plan| plan.identity == identity) {
        Some(plan) => plan,
        None => build_window_capture_plan(window, identity)?,
    };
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
                    paint.send_modify(|n| *n += 1);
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
        !ready.is_closed() && current_window_capture_identity(window)? == identity,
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
    fn a_registration_is_listed_until_it_is_dropped() {
        let registration = Registration::new(4242, 7).unwrap();
        assert!(own_streams().contains(&(4242, 7)));
        drop(registration);
        assert!(!own_streams().contains(&(4242, 7)));
    }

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

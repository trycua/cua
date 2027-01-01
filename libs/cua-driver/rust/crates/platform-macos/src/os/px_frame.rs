// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The one place that turns window screenshot pixels into screen points. A missing window is a
//! refusal, never a guess (#2237).

use super::gate;
use crate::{
    ax::exact_target::GATE_PHASE_WINDOWSERVER,
    capture::{self, KnownSize, SizeUnknown},
    event_cache::Bounded,
    windows::{self, describe_window_coalesced_within, WindowBounds, WindowDescription},
};
use cua_driver_core::{
    command::DeliveryMode,
    desktop_state::spawn_blocking,
    image_utils::RgbaFrame,
    os::{backing_scale, PixelPoint, Refusal, RefusalCode},
};
use std::{
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
    time::Instant,
};

/// A window's screen origin plus the physical-pixels-per-logical-point scale
/// of its `screencapture` output.
#[derive(Debug, Clone)]
pub struct WindowPxFrame {
    pub bounds: WindowBounds,
    /// Physical capture pixels per logical point (1.0 non-Retina, 2.0 Retina).
    pub scale: f64,
    pub native_size: (u32, u32),
}

impl WindowPxFrame {
    /// The screen point and the window-local point of a capture pixel.
    pub fn to_screen(&self, cx: f64, cy: f64) -> ((f64, f64), (f64, f64)) {
        let (lx, ly) = (cx / self.scale, cy / self.scale);
        ((self.bounds.x + lx, self.bounds.y + ly), (lx, ly))
    }
}

/// Refuse a window-local point outside the window at `bounds`.
pub fn refuse_outside(
    wid: u32,
    (lx, ly): (f64, f64),
    bounds: &WindowBounds,
) -> Result<(), Refusal> {
    if lx >= 0.0 && ly >= 0.0 && lx <= bounds.width && ly <= bounds.height {
        return Ok(());
    }
    Err(outside(wid, (lx, ly), bounds))
}

pub(crate) fn outside(wid: u32, (lx, ly): (f64, f64), bounds: &WindowBounds) -> Refusal {
    let whole = |value: f64| value.round() as i32;
    let (width, height) = (whole(bounds.width), whole(bounds.height));
    Refusal::new(
        RefusalCode::InvalidArguments,
        format!("the point is outside window {wid}, which is {width}x{height} points"),
    )
    .reason("point_outside_window")
    .target(None, u64::from(wid))
    .at(PixelPoint {
        window: (whole(lx), whole(ly)),
        screen: Some((whole(bounds.x + lx), whole(bounds.y + ly))),
    })
}

/// Where `window_id` is and how large its capture pixels are. Only a window whose size is not known
/// yet, a sheet or a panel is measured with a capture (#2237, #9254). Blocks.
pub fn resolve_window_px_frame(window_id: u32) -> Result<WindowPxFrame, Refusal> {
    resolve(None, window_id).map(|(frame, _)| frame)
}

/// Without a caller deadline, a lookup that stops anyway is a refusal.
fn resolve(
    pid: Option<i32>,
    window_id: u32,
) -> Result<(WindowPxFrame, WindowDescription), Refusal> {
    let phase = AtomicU8::new(GATE_PHASE_WINDOWSERVER);
    match resolve_within_phase(pid, window_id, None, Some(&phase)) {
        Bounded::Ready(resolved) => resolved,
        Bounded::TimedOut => Err(gate::px_frame_timeout_refusal(
            pid,
            window_id,
            gate::Stalled::at_phase(phase.load(Ordering::Acquire)),
        )),
    }
}

#[cfg(test)]
fn resolve_within(
    pid: Option<i32>,
    window_id: u32,
    deadline: Option<Instant>,
) -> Bounded<Result<(WindowPxFrame, WindowDescription), Refusal>> {
    resolve_within_phase(pid, window_id, deadline, None)
}

fn resolve_within_phase(
    pid: Option<i32>,
    window_id: u32,
    deadline: Option<Instant>,
    phase: Option<&AtomicU8>,
) -> Bounded<Result<(WindowPxFrame, WindowDescription), Refusal>> {
    resolve_with(
        pid,
        window_id,
        || describe_window_coalesced_within(window_id, deadline),
        |window| capture::known_window_size_within_phase(window, deadline, phase),
        |window| capture::native_image_within(window, deadline),
    )
}

pub(super) fn resolve_with(
    pid: Option<i32>,
    window_id: u32,
    describe: impl FnOnce() -> Bounded<Option<WindowDescription>>,
    known_size: impl FnOnce(&WindowDescription) -> Bounded<Result<KnownSize, SizeUnknown>>,
    capture: impl FnOnce(&WindowDescription) -> Bounded<Result<RgbaFrame, Refusal>>,
) -> Bounded<Result<(WindowPxFrame, WindowDescription), Refusal>> {
    let started = Instant::now();
    let Bounded::Ready(described) = describe() else {
        return Bounded::TimedOut;
    };
    let Some(window) = described.filter(|window| framed(window, pid)) else {
        return Bounded::Ready(Err(windows::gone(window_id)));
    };
    let bounds = window.bounds.clone();
    let (native_size, scale, px_frame_source, why) = match known_size(&window) {
        Bounded::TimedOut => return Bounded::TimedOut,
        Bounded::Ready(Ok(known)) => (known.pixels, known.scale, known.source, None),
        Bounded::Ready(Err(SizeUnknown::PanelServiceTimedOut)) => {
            let refusal =
                gate::px_frame_timeout_refusal(window.pid, window_id, gate::Stalled::PanelService);
            return Bounded::Ready(Err(refusal));
        }
        Bounded::Ready(Err(SizeUnknown::NeedsCapture(why))) => {
            let image = match capture(&window) {
                Bounded::TimedOut => return Bounded::TimedOut,
                Bounded::Ready(Ok(image)) => image,
                Bounded::Ready(Err(err)) => return Bounded::Ready(Err(err)),
            };
            let size = match image.dimensions() {
                Ok(size) => size,
                Err(err) => return Bounded::Ready(Err(err.into())),
            };
            let scale = match backing_scale((bounds.width, bounds.height), size) {
                Ok(scale) => scale,
                Err(err) => return Bounded::Ready(Err(err)),
            };
            (size, scale, "captured", Some(why))
        }
    };
    let elapsed_us = started.elapsed().as_micros() as u64;
    tracing::debug!(window_id, px_frame_source, why, elapsed_us, "pixel frame");
    let frame = WindowPxFrame {
        bounds,
        scale,
        native_size,
    };
    Bounded::Ready(Ok((frame, window)))
}

/// Whether `info` is eligible to resolve pixel-frame dimensions from a cached
/// screenshot or display-contained bounds without issuing a capture.
pub(crate) fn cached_dimensions_eligible(info: &WindowDescription, foreground: bool) -> bool {
    foreground || (info.layer == 0 && info.is_on_screen && info.alpha > 0.0)
}

/// Result of resolving a window's pixel frame strictly without capturing it.
pub(super) enum FrameWithoutCapture {
    Ready(WindowPxFrame, &'static str),
    NeedsCapture,
    TimedOut(gate::Stalled),
}

/// Resolve `window`'s pixel frame strictly without capturing it, bounded by
/// `deadline`. Returns [`FrameWithoutCapture::NeedsCapture`] when a capture is
/// required so the caller falls back to the full path, or
/// [`FrameWithoutCapture::TimedOut`] attributed to the stage that timed out.
pub(super) fn try_resolve_frame_without_capture_within(
    window: &WindowDescription,
    deadline: Instant,
    phase: Option<&AtomicU8>,
) -> FrameWithoutCapture {
    let known = match capture::known_window_size_within_phase(window, Some(deadline), phase) {
        Bounded::TimedOut => return FrameWithoutCapture::TimedOut(gate::Stalled::WindowServer),
        Bounded::Ready(Err(SizeUnknown::PanelServiceTimedOut)) => {
            return FrameWithoutCapture::TimedOut(gate::Stalled::PanelService);
        }
        Bounded::Ready(Ok(known)) => known,
        Bounded::Ready(Err(SizeUnknown::NeedsCapture(_))) => {
            return FrameWithoutCapture::NeedsCapture;
        }
    };
    FrameWithoutCapture::Ready(
        WindowPxFrame {
            bounds: window.bounds.clone(),
            scale: known.scale,
            native_size: known.pixels,
        },
        known.source,
    )
}

/// Whether `window` is `pid`'s and has a rectangle: rows without bounds read as 0×0.
pub(crate) fn framed(window: &WindowDescription, pid: Option<i32>) -> bool {
    let WindowBounds {
        x,
        y,
        width,
        height,
    } = window.bounds;
    pid.is_none_or(|pid| window.pid == pid)
        && [x, y, width, height].iter().all(|v| v.is_finite())
        && width > 0.0
        && height > 0.0
}

/// `window_id`'s frame, and the facts it was read from, so that the caller's
/// gate need not read them again. A background action waits at most
/// [`gate::HARD_DEADLINE`] for it.
pub(crate) async fn resolve_for(
    delivery: DeliveryMode,
    pid: i32,
    window_id: u32,
) -> Result<(WindowPxFrame, WindowDescription), Refusal> {
    if delivery.is_foreground() {
        return resolve_or_refuse(pid, window_id).await;
    }
    resolve_or_refuse_within(pid, window_id, Instant::now() + gate::HARD_DEADLINE).await
}

/// [`resolve_for`] a foreground action.
pub(crate) async fn resolve_or_refuse(
    pid: i32,
    window_id: u32,
) -> Result<(WindowPxFrame, WindowDescription), Refusal> {
    spawn_blocking(move || resolve(Some(pid), window_id))
        .await
        .map_err(Refusal::task)?
}

/// Like [`resolve_or_refuse`], refusing once `deadline` is reached, without
/// queuing duplicate `describe_window` IPCs while waiting on a single-flight
/// lookup or capture.
pub(crate) async fn resolve_or_refuse_within(
    pid: i32,
    window_id: u32,
    deadline: Instant,
) -> Result<(WindowPxFrame, WindowDescription), Refusal> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(gate::windowserver_timeout_refusal(pid, window_id));
    }
    let phase = Arc::new(AtomicU8::new(GATE_PHASE_WINDOWSERVER));
    let worker_phase = Arc::clone(&phase);
    let lookup = spawn_blocking(move || {
        resolve_within_phase(Some(pid), window_id, Some(deadline), Some(&worker_phase))
    });
    match tokio::time::timeout(remaining, lookup).await {
        Ok(Ok(Bounded::Ready(resolved))) => resolved,
        Ok(Ok(Bounded::TimedOut)) | Err(_) => Err(gate::px_frame_timeout_refusal(
            pid,
            window_id,
            gate::Stalled::at_phase(phase.load(Ordering::Acquire)),
        )),
        Ok(Err(err)) => Err(Refusal::task(err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(scale: f64) -> WindowPxFrame {
        WindowPxFrame {
            bounds: WindowBounds {
                x: 100.0,
                y: 580.0,
                width: 500.0,
                height: 500.0,
            },
            scale,
            native_size: ((500. * scale) as u32, (500. * scale) as u32),
        }
    }

    #[test]
    fn resolves_window_local_pixels_to_screen_at_each_scale() {
        let expected = ((130.0, 620.0), (30.0, 40.0));
        assert_eq!(frame(1.0).to_screen(30.0, 40.0), expected);
        // A point 60 capture px in is 30 pt in.
        assert_eq!(frame(2.0).to_screen(60.0, 80.0), expected);
    }

    #[test]
    fn a_window_without_a_rectangle_or_of_another_app_has_no_frame() {
        let window = |width| WindowDescription {
            window_id: 7,
            pid: 42,
            app_name: "App".into(),
            title: String::new(),
            bounds: WindowBounds {
                width,
                ..frame(1.0).bounds
            },
            layer: 0,
            is_on_screen: true,
            alpha: 1.0,
        };
        assert!(framed(&window(500.0), None));
        assert!(framed(&window(500.0), Some(42)));
        assert!(!framed(&window(500.0), Some(43)));
        assert!(!framed(&window(0.0), Some(42)));
        assert!(!framed(&window(f64::NAN), Some(42)));
    }

    fn window() -> WindowDescription {
        WindowDescription {
            window_id: 55,
            pid: 42,
            app_name: "App".into(),
            title: String::new(),
            bounds: frame(1.0).bounds,
            layer: 0,
            is_on_screen: true,
            alpha: 1.0,
        }
    }

    fn assert_windowserver_busy(refusal: &Refusal) {
        assert_eq!(refusal.code(), "facility_unavailable");
        assert!(format!("{refusal:?}").contains(gate::WINDOWSERVER_BUSY));
    }

    #[test]
    fn a_size_lookup_that_gives_up_refuses_without_a_capture() {
        let resolved = resolve_with(
            None,
            55,
            || Bounded::Ready(Some(window())),
            |_| Bounded::Ready(Err(SizeUnknown::PanelServiceTimedOut)),
            |_| panic!("must not capture after the panel service did not answer"),
        );
        let Bounded::Ready(Err(refusal)) = resolved else {
            panic!("expected a refusal, got {resolved:?}");
        };
        assert_windowserver_busy(&refusal);
        assert_eq!(gate::refusal_stop(&refusal), "hard_timeout_panel");
        assert!(!refusal
            .fault()
            .unwrap()
            .detail
            .contains("WindowServer did not describe the window in time"));
    }

    #[test]
    fn a_caller_deadline_that_expires_is_still_a_timeout() {
        let expired = Some(Instant::now());
        assert!(matches!(
            resolve_within(Some(42), 55, expired),
            Bounded::TimedOut
        ));
        assert!(matches!(
            resolve_with(
                None,
                55,
                || Bounded::Ready(Some(window())),
                |_| Bounded::TimedOut,
                |_| panic!("must not capture past the deadline"),
            ),
            Bounded::TimedOut
        ));
    }

    #[tokio::test]
    async fn an_expired_deadline_refuses_the_action() {
        let refusal = resolve_or_refuse_within(42, 55, Instant::now())
            .await
            .expect_err("must refuse");
        assert_windowserver_busy(&refusal);
    }
}

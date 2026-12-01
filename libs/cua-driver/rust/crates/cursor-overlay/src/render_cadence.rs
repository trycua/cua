// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Agent cursor render cadence diagnostics (RFC #4070).
//!
//! Every platform render loop drives one shared surface for all sessions, so
//! the cadence is process-wide. A loop declares its nominal active frame
//! interval once, records each frame it submits while active, and marks the
//! moment it parks. The meter keeps aggregate timing for the latest active
//! burst only: no coordinates, sessions, or pixels.
//!
//! The meter measures frames the render loop submitted to the platform
//! surface. It does not observe display presentation, so a compositor or
//! display that drops submitted frames is not visible here.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use cua_driver_contract::RenderCadenceOutput;

/// An interval longer than this multiple of the target counts as late.
const LATE_FACTOR: f64 = 1.5;

/// Aggregate timing for one render loop's latest active burst.
#[derive(Debug, Clone)]
pub struct RenderCadenceMeter {
    target: Option<Duration>,
    limitation: Option<String>,
    active: bool,
    burst_start: Option<Instant>,
    last_frame: Option<Instant>,
    frames: u64,
    late_frames: u64,
    max_interval: Duration,
}

impl RenderCadenceMeter {
    pub const fn new() -> Self {
        Self {
            target: None,
            limitation: None,
            active: false,
            burst_start: None,
            last_frame: None,
            frames: 0,
            late_frames: 0,
            max_interval: Duration::ZERO,
        }
    }

    /// Declare the loop's nominal active frame interval and clear any
    /// limitation from an earlier backend.
    pub fn set_target(&mut self, interval: Duration) {
        *self = Self::new();
        self.target = Some(interval);
    }

    /// Declare that the overlay is drawn by something this process cannot
    /// time, such as a compositor-side renderer.
    pub fn set_limitation(&mut self, reason: impl Into<String>) {
        *self = Self::new();
        self.limitation = Some(reason.into());
    }

    /// The loop is ticking at frame cadence. After a park this starts a new
    /// burst and discards the previous burst's timing, whether or not any
    /// frame of the new burst is accepted.
    pub fn wake(&mut self) {
        if self.active {
            return;
        }
        self.active = true;
        self.burst_start = None;
        self.last_frame = None;
        self.frames = 0;
        self.late_frames = 0;
        self.max_interval = Duration::ZERO;
    }

    /// Record one frame the platform accepted at `now`.
    pub fn frame(&mut self, now: Instant) {
        self.wake();
        let Some(last) = self.last_frame else {
            self.burst_start = Some(now);
            self.last_frame = Some(now);
            self.frames = 1;
            return;
        };
        let interval = now.saturating_duration_since(last);
        self.max_interval = self.max_interval.max(interval);
        if self
            .target
            .is_some_and(|target| interval.as_secs_f64() > target.as_secs_f64() * LATE_FACTOR)
        {
            self.late_frames += 1;
        }
        self.last_frame = Some(now);
        self.frames += 1;
    }

    /// The loop stopped ticking at frame cadence. The burst's timing stays
    /// readable until the loop wakes again.
    pub fn park(&mut self) {
        self.active = false;
    }

    pub fn snapshot(&self) -> RenderCadenceOutput {
        let span = self
            .burst_start
            .zip(self.last_frame)
            .map(|(start, last)| last.saturating_duration_since(start))
            .filter(|span| !span.is_zero() && self.frames >= 2);
        RenderCadenceOutput {
            target_hz: self.target.map(|t| 1.0 / t.as_secs_f64()),
            active: self.active,
            frames: self.frames,
            achieved_hz: span.map(|span| (self.frames - 1) as f64 / span.as_secs_f64()),
            max_interval_ms: (self.frames >= 2).then_some(self.max_interval.as_secs_f64() * 1000.0),
            late_frames: self.late_frames,
            limitation: self.limitation.clone(),
        }
    }
}

impl Default for RenderCadenceMeter {
    fn default() -> Self {
        Self::new()
    }
}

static METER: Mutex<RenderCadenceMeter> = Mutex::new(RenderCadenceMeter::new());

fn with_meter<R>(f: impl FnOnce(&mut RenderCadenceMeter) -> R) -> R {
    let mut guard = METER.lock().unwrap_or_else(|poison| poison.into_inner());
    f(&mut guard)
}

/// Declare this process's overlay render loop and its active frame interval.
pub fn set_target(interval: Duration) {
    with_meter(|m| m.set_target(interval));
}

/// Declare that this process cannot time the overlay's frames.
pub fn set_limitation(reason: impl Into<String>) {
    with_meter(|m| m.set_limitation(reason));
}

/// Record that the overlay render loop is ticking at frame cadence.
pub fn note_wake() {
    with_meter(RenderCadenceMeter::wake);
}

/// Record one overlay frame the platform accepted.
pub fn note_frame() {
    let now = Instant::now();
    with_meter(|m| m.frame(now));
}

/// Record that the overlay render loop parked.
pub fn note_park() {
    with_meter(RenderCadenceMeter::park);
}

/// The process's render cadence, or `None` when no overlay loop has started.
pub fn snapshot() -> Option<RenderCadenceOutput> {
    with_meter(|m| (m.target.is_some() || m.limitation.is_some()).then(|| m.snapshot()))
}

/// Parks the meter when dropped, so a render loop that exits for any reason,
/// including an error, never leaves the cadence reported as active.
#[must_use = "the guard parks the meter when it is dropped"]
pub struct ParkOnExit;

impl Drop for ParkOnExit {
    fn drop(&mut self) {
        note_park();
    }
}

/// Add the process's `render_cadence` to a `get_agent_cursor_state` payload.
/// The key stays absent until an overlay loop has started.
pub fn attach(mut state: serde_json::Value) -> serde_json::Value {
    if let (Some(cadence), Some(object)) = (snapshot(), state.as_object_mut()) {
        if let Ok(value) = serde_json::to_value(cadence) {
            object.insert("render_cadence".into(), value);
        }
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: Duration = Duration::from_millis(16);

    /// Serialises the tests that touch the process-wide meter.
    static GLOBAL_METER_TEST: Mutex<()> = Mutex::new(());

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn steady_burst_reports_its_achieved_rate_and_parks() {
        let mut meter = RenderCadenceMeter::new();
        meter.set_target(TARGET);
        let t0 = Instant::now();
        for i in 0..=10 {
            meter.frame(t0 + ms(20 * i));
        }
        let live = meter.snapshot();
        assert!(live.active);
        assert_eq!(live.frames, 11);
        assert_eq!(live.target_hz, Some(62.5));
        assert_eq!(live.achieved_hz, Some(50.0));
        assert_eq!(live.max_interval_ms, Some(20.0));
        assert_eq!(live.late_frames, 0);
        assert_eq!(live.limitation, None);

        meter.park();
        let parked = meter.snapshot();
        assert!(!parked.active);
        assert_eq!(parked.achieved_hz, Some(50.0), "parking keeps the burst");
    }

    #[test]
    fn long_intervals_count_as_late_frames() {
        let mut meter = RenderCadenceMeter::new();
        meter.set_target(TARGET);
        let t0 = Instant::now();
        // 16 ms, 16 ms, then a 40 ms stall, then 16 ms.
        for at in [0, 16, 32, 72, 88] {
            meter.frame(t0 + ms(at));
        }
        let s = meter.snapshot();
        assert_eq!(s.frames, 5);
        assert_eq!(s.late_frames, 1);
        assert_eq!(s.max_interval_ms, Some(40.0));
        assert_eq!(s.achieved_hz, Some(4.0 / 0.088));
    }

    #[test]
    fn a_frame_after_park_starts_a_new_burst() {
        let mut meter = RenderCadenceMeter::new();
        meter.set_target(TARGET);
        let t0 = Instant::now();
        meter.frame(t0);
        meter.frame(t0 + ms(100));
        meter.park();
        // The idle gap before this frame is not a frame interval.
        meter.frame(t0 + ms(5_000));
        let s = meter.snapshot();
        assert!(s.active);
        assert_eq!(s.frames, 1);
        assert_eq!(s.late_frames, 0);
        assert_eq!(s.achieved_hz, None);
        assert_eq!(s.max_interval_ms, None);
    }

    #[test]
    fn an_exiting_render_loop_parks_the_meter() {
        let _serial = GLOBAL_METER_TEST.lock().unwrap_or_else(|p| p.into_inner());
        set_target(TARGET);
        {
            let _cadence = ParkOnExit;
            note_frame();
            assert!(snapshot().is_some_and(|s| s.active));
        }
        assert!(snapshot().is_some_and(|s| !s.active && s.frames == 1));
    }

    #[test]
    fn a_burst_with_no_accepted_frames_is_active_and_empty() {
        let mut meter = RenderCadenceMeter::new();
        meter.set_target(TARGET);
        let t0 = Instant::now();
        meter.frame(t0);
        meter.frame(t0 + ms(16));
        meter.park();
        // Ticking again, but every upload is rejected.
        meter.wake();
        let s = meter.snapshot();
        assert!(s.active);
        assert_eq!(s.frames, 0);
        assert_eq!(s.achieved_hz, None);
        // The first accepted frame starts the burst's timing.
        meter.frame(t0 + ms(1_000));
        meter.frame(t0 + ms(1_016));
        let s = meter.snapshot();
        assert_eq!(s.frames, 2);
        assert_eq!(s.max_interval_ms, Some(16.0));
        assert_eq!(s.late_frames, 0);
    }

    #[test]
    fn a_compositor_drawn_overlay_reports_its_limitation_without_rates() {
        let mut meter = RenderCadenceMeter::new();
        meter.set_target(TARGET);
        meter.set_limitation("drawn by the compositor");
        let s = meter.snapshot();
        assert_eq!(s.target_hz, None);
        assert_eq!(s.achieved_hz, None);
        assert_eq!(s.limitation.as_deref(), Some("drawn by the compositor"));
    }
}

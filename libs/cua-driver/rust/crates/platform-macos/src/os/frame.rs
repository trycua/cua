// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Move and size a window through Accessibility, confirmed by WindowServer.

use super::observe::Window;
use cua_driver_core::{
    desktop_state::desktop,
    os_backend::{FrameReadback, Rect, Refusal, RefusalCode, Verified},
};
use std::time::{Duration, Instant};
pub(crate) mod parking;

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct Frame {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl From<Rect> for Frame {
    fn from([x, y, width, height]: Rect) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

impl From<Frame> for Rect {
    fn from(frame: Frame) -> Self {
        [frame.x, frame.y, frame.width, frame.height]
    }
}

/// Which AX attributes of a frame to write. Position goes first: on macOS Tahoe, writing it right
/// after the size can silently restore the old size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Writes {
    position: bool,
    size: bool,
}

/// A window and the frame it is to have.
struct Placement {
    pid: u32,
    window_id: u32,
    frame: Frame,
}

impl Frame {
    fn is_valid(self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width > 0.0
            && self.height > 0.0
    }

    fn is_thumbnail_of(self, logical: Self) -> bool {
        self.width + 2.0 < logical.width && self.height + 2.0 < logical.height
    }

    fn with_current_size(self, current: Self) -> Self {
        Self {
            width: current.width,
            height: current.height,
            ..self
        }
    }

    fn approximately_eq(self, other: Self, tolerance: f64) -> bool {
        self.position_approximately_eq(other, tolerance)
            && self.size_approximately_eq(other, tolerance)
    }

    fn position_approximately_eq(self, other: Self, tolerance: f64) -> bool {
        (self.x - other.x).abs() <= tolerance && (self.y - other.y).abs() <= tolerance
    }

    fn size_approximately_eq(self, other: Self, tolerance: f64) -> bool {
        (self.width - other.width).abs() <= tolerance
            && (self.height - other.height).abs() <= tolerance
    }
}

/// How far apart, in points, two equal frames may be.
const TOLERANCE: f64 = 2.0;

/// What has to be written again.
fn corrective_writes(requested: Frame, observed: Frame) -> Writes {
    Writes {
        position: !requested.position_approximately_eq(observed, TOLERANCE),
        size: !requested.size_approximately_eq(observed, TOLERANCE),
    }
}

/// Stage Manager can report a thumbnail through WindowServer. AX keeps the logical size, so a move
/// of a fixed-size window can skip the AXSize write.
fn initial_writes(requested: Frame, ax: Option<Frame>, window_server: Option<Frame>) -> Writes {
    let current = ax.filter(|frame| frame.is_valid()).or(window_server);
    let sized = |frame| requested.size_approximately_eq(frame, TOLERANCE);
    Writes {
        position: true,
        size: !current.is_some_and(sized),
    }
}

/// Gap between two looks at a frame when no window event arrives, between two
/// corrections, and how long a frame with two written components must match.
const FRAME_TICK: Duration = Duration::from_millis(50);
/// How long the app may take to apply the frame.
const FRAME_SETTLE: Duration = Duration::from_secs(1);
/// How many corrections a frame that does not settle gets.
const FRAME_CORRECTIONS: u32 = 6;

/// When to look at a written frame again, correct it, or stop.
struct FrameSettle {
    deadline: Instant,
    next_correction: Instant,
    corrections: u32,
    /// Position and size were both written, so one can still roll the other
    /// back after a match.
    can_roll_back: bool,
    matched_since: Option<Instant>,
}

struct FrameStep {
    /// Write the component that differs again.
    correct: bool,
    /// Wait for a window event until then; `None` when the wait is over.
    wait_until: Option<Instant>,
}

impl FrameSettle {
    fn new(now: Instant, can_roll_back: bool) -> Self {
        Self {
            deadline: now + FRAME_SETTLE,
            next_correction: now + FRAME_TICK,
            corrections: 0,
            can_roll_back,
            matched_since: None,
        }
    }

    /// What follows a read at `now` that did or did not match the request.
    fn next(&mut self, now: Instant, matches: bool) -> FrameStep {
        self.matched_since = matches.then(|| self.matched_since.unwrap_or(now));
        let settled = self
            .matched_since
            .is_some_and(|since| !self.can_roll_back || now >= since + FRAME_TICK);
        if settled || now >= self.deadline {
            return FrameStep {
                correct: false,
                wait_until: None,
            };
        }
        let correct = self.corrections < FRAME_CORRECTIONS && now >= self.next_correction;
        if correct {
            self.corrections += 1;
            self.next_correction = now + FRAME_TICK;
        }
        let held = self.matched_since.unwrap_or(now) + FRAME_TICK;
        FrameStep {
            correct,
            wait_until: Some(held.min(self.deadline)),
        }
    }
}

fn window_server_frame(window_id: u32) -> Option<Frame> {
    crate::windows::window_bounds_by_id(window_id).map(|bounds| Frame {
        x: bounds.x,
        y: bounds.y,
        width: bounds.width,
        height: bounds.height,
    })
}

pub(crate) fn set(window: &Window, to: Rect) -> Result<FrameReadback, Refusal> {
    let target = window.target();
    let to = Placement {
        pid: target.pid.0,
        window_id: target.window.0 as u32,
        frame: to.into(),
    };
    if !crate::virtual_display::has_displays() {
        return apply(&to, Operation::Direct);
    }
    apply(&to, Operation::Move(&mut parking::lock()))
}

/// The app lets nobody move the window, or size it.
fn fixed(part: &str) -> Refusal {
    Refusal::new(
        RefusalCode::OperationFailed,
        format!("the app does not let the window's {part} be set"),
    )
    .reason("frame_not_settable")
}

enum Operation<'a> {
    Direct,
    Move(&'a mut parking::Journal),
    Restore(
        &'a parking::Parked,
        Option<&'a cua_driver_core::os_backend::DisplayInfo>,
    ),
}

fn apply(to: &Placement, mut operation: Operation<'_>) -> Result<FrameReadback, Refusal> {
    use crate::ax::bindings::{
        copy_bool_attr, element_screen_rect, is_attribute_settable, kAXErrorSuccess,
        perform_action, set_bool_attr, set_point_attr, set_size_attr, window_of_app, Ax,
    };

    // AX writes to a window of this process run inline, on a worker thread,
    // and trip AppKit's main-thread assertion (#4323).
    if to.pid == std::process::id() {
        return Err(Refusal::new(
            RefusalCode::OperationFailed,
            "a window of the driver's own process can't be moved",
        )
        .reason("own_window"));
    }
    let (pid, window_id, requested) = (to.pid as i32, to.window_id, to.frame);
    unsafe {
        let app = Ax::app_within(pid, 2.0)
            .ok_or_else(|| Refusal::failed(format!("no accessibility element for pid {pid}")))?;
        let window = window_of_app(*app, pid, window_id).ok_or_else(|| {
            Refusal::failed(format!(
                "pid {pid} lists no AXWindow for window {window_id}"
            ))
        })?;
        window.set_timeout(2.0);
        let target = *window;
        let before = window_server_frame(window_id);
        let logical = element_screen_rect(target).map(Frame::from);
        // On a smaller display even a fixed-size window can return its title bar to the visible
        // area.
        let requested = if matches!(operation, Operation::Restore(..))
            && !is_attribute_settable(target, "AXSize")
        {
            logical
                .filter(|f| f.is_valid())
                .or(before)
                .map_or(requested, |current| requested.with_current_size(current))
        } else {
            requested
        };
        let writes = initial_writes(requested, logical, before);
        if !is_attribute_settable(target, "AXPosition") {
            return Err(fixed("position"));
        }
        if writes.size && !is_attribute_settable(target, "AXSize") {
            return Err(fixed("size"));
        }
        let before =
            before.ok_or_else(|| Refusal::failed(format!("window {window_id} has no frame")))?;
        let current = logical.filter(|f| f.is_valid()).unwrap_or(before);
        let minimized = if matches!(operation, Operation::Direct) {
            None
        } else {
            copy_bool_attr(target, "AXMinimized")
        };
        let pending = match &mut operation {
            Operation::Direct => None,
            Operation::Move(journal) => journal
                .prepare(
                    to,
                    current,
                    minimized,
                    before.is_thumbnail_of(current),
                    !is_attribute_settable(target, "AXSize"),
                )
                .map_err(Refusal::failed)?,
            Operation::Restore(_, Some(display)) if !parking::overlaps(display, current) => {
                return Err(Refusal::failed("the window has left the agent display"));
            }
            Operation::Restore(..) => {
                if minimized == Some(true) {
                    crate::input::skylight::invalidate_primed_key_windows_for_pid(pid);
                    set_bool_attr(target, "AXMinimized", false);
                    crate::input::skylight::invalidate_primed_key_windows_for_pid(pid);
                }
                None
            }
        };
        let mut epoch = desktop().snapshot().epoch;
        let mut mutation_errors = Vec::new();
        let write = |writes: Writes| {
            let position = || set_point_attr(target, "AXPosition", requested.x, requested.y);
            let size = || set_size_attr(target, "AXSize", requested.width, requested.height);
            [
                ("AXPosition", writes.position.then(position)),
                ("AXSize", writes.size.then(size)),
            ]
            .into_iter()
            .filter_map(|(attribute, error)| {
                let error = error.filter(|error| *error != kAXErrorSuccess)?;
                Some(format!("{attribute} was rejected with AXError {error}"))
            })
        };
        mutation_errors.extend(write(writes));

        let mut observed = None;
        let mut settle = FrameSettle::new(Instant::now(), writes.size);
        loop {
            // Confirmation comes from WindowServer, not the AX values written
            // above. This is also the coordinate source exposed by list_windows.
            let frame = window_server_frame(window_id);
            observed = frame.or(observed);
            let matches = frame.is_some_and(|frame| frame.approximately_eq(requested, TOLERANCE));
            let next = settle.next(Instant::now(), matches);
            // Tahoe can roll one write back while settling the other, so correct only what still
            // differs.
            if next.correct {
                if let Some(rect) = element_screen_rect(target) {
                    mutation_errors.extend(write(corrective_writes(requested, rect.into())));
                }
            }
            let Some(until) = next.wait_until else {
                break;
            };
            // The window's own move and resize events wake the next read.
            desktop().changed_after(epoch, until);
            epoch = desktop().snapshot().epoch;
        }
        let settled = || {
            element_screen_rect(target)
                .map(Frame::from)
                .filter(|f| f.is_valid())
        };
        match operation {
            Operation::Direct => {}
            Operation::Move(journal) => {
                if let Some(pending) = pending {
                    if let Some(frame) = settled().or(observed) {
                        journal.finish(pending, frame);
                    }
                }
            }
            Operation::Restore(entry, _) => {
                if entry.minimized.or(minimized) == Some(true) {
                    crate::input::skylight::invalidate_primed_key_windows_for_pid(pid);
                    set_bool_attr(target, "AXMinimized", true);
                    crate::input::skylight::invalidate_primed_key_windows_for_pid(pid);
                } else if !entry.thumbnail
                    && observed.is_some_and(|f| f.is_thumbnail_of(requested))
                    && settled().is_some_and(|f| f.approximately_eq(requested, TOLERANCE))
                {
                    // Stage Manager is showing a scaled down copy of a formerly full window.
                    crate::input::skylight::invalidate_primed_key_windows_for_pid(pid);
                    perform_action(target, "AXRaise");
                    crate::input::skylight::invalidate_primed_key_windows_for_pid(pid);
                }
            }
        }
        Ok(FrameReadback {
            requested: requested.into(),
            before: Some(before.into()),
            after: observed.map(Into::into),
            tolerance: TOLERANCE,
            errors: mutation_errors,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_that_matches_ends_the_wait_and_two_written_components_must_hold() {
        let start = Instant::now();
        let mut one = FrameSettle::new(start, false);
        assert!(one.next(start, true).wait_until.is_none());

        let mut two = FrameSettle::new(start, true);
        let ms = Duration::from_millis;
        assert_eq!(two.next(start, true).wait_until, Some(start + FRAME_TICK));
        // Rolled back inside the hold: the match starts over.
        assert!(two.next(start + ms(20), false).wait_until.is_some());
        assert!(two.next(start + ms(40), true).wait_until.is_some());
        assert!(two.next(start + ms(60), true).wait_until.is_some());
        assert!(two.next(start + ms(90), true).wait_until.is_none());
    }

    #[test]
    fn a_frame_that_never_matches_gets_paced_corrections_until_the_deadline() {
        let start = Instant::now();
        let mut settle = FrameSettle::new(start, true);
        let mut corrected = Vec::new();
        // Window events can wake the wait far more often than the tick.
        for at in 0u64.. {
            let step = settle.next(start + Duration::from_millis(at), false);
            if step.correct {
                corrected.push(at);
            }
            if step.wait_until.is_none() {
                assert_eq!(u128::from(at), FRAME_SETTLE.as_millis());
                break;
            }
        }
        assert_eq!(corrected, [50, 100, 150, 200, 250, 300]);
    }

    const AT: fn([f64; 4]) -> Frame = Frame::from;

    #[test]
    fn a_frame_needs_a_real_size_and_matches_within_two_points() {
        let frame = AT([10.0, 20.0, 800.0, 600.0]);
        assert!(frame.is_valid());
        assert!(!AT([0.0, 0.0, 0.0, 600.0]).is_valid());
        assert!(!AT([f64::NAN, 0.0, 800.0, 600.0]).is_valid());
        assert!(frame.approximately_eq(AT([11.5, 19.0, 799.0, 601.0]), 2.0));
        assert!(!frame.approximately_eq(AT([13.0, 20.0, 800.0, 600.0]), 2.0));
    }

    #[test]
    fn the_size_is_written_only_when_it_changes() {
        let logical = AT([414.0, 560.0, 230.0, 408.0]);
        let moved = AT([-1100.0, 150.0, 230.0, 408.0]);
        let sized = AT([414.0, 560.0, 500.0, 408.0]);
        // Stage Manager: AX keeps the size, WindowServer reports a thumbnail.
        let thumbnail = AT([3381.0, 1123.0, 44.0, 104.0]);
        assert!(thumbnail.is_thumbnail_of(logical));
        assert!(!AT([414.0, 560.0, 229.0, 407.0]).is_thumbnail_of(logical));
        let empty = AT([0.0, 0.0, 0.0, 408.0]);
        for (to, ax, server, resized) in [
            (moved, Some(logical), Some(logical), false),
            (moved, Some(logical), Some(thumbnail), false),
            (sized, Some(logical), Some(logical), true),
            // Without a usable AX frame WindowServer's counts.
            (moved, None, Some(logical), false),
            (moved, Some(empty), Some(logical), false),
            (moved, None, None, true),
        ] {
            let first = initial_writes(to, ax, server);
            assert_eq!((first.position, first.size), (true, resized));
        }
        // A correction writes only what did not settle.
        for (to, position, size) in [
            (moved, true, false),
            (sized, false, true),
            (logical, false, false),
        ] {
            assert_eq!(corrective_writes(to, logical), Writes { position, size });
        }
    }

    #[test]
    fn the_drivers_own_window_is_refused_before_accessibility_is_asked() {
        let to = Placement {
            pid: std::process::id(),
            window_id: 1,
            frame: AT([0.0, 0.0, 800.0, 600.0]),
        };
        let refused = apply(&to, Operation::Direct);
        let refused = refused.unwrap_err();
        assert_eq!(refused.fault().unwrap().reason, Some("own_window"));
    }
}

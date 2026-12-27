// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_contract::SetWindowFrameInput;
use cua_driver_core::desktop_state::desktop;
use std::time::{Duration, Instant};
pub(crate) mod parking;

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct Frame {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl Frame {
    fn from_input(input: &SetWindowFrameInput) -> Self {
        Self {
            x: input.x,
            y: input.y,
            width: input.width,
            height: input.height,
        }
    }

    fn from_ax(rect: [f64; 4]) -> Self {
        Self {
            x: rect[0],
            y: rect[1],
            width: rect[2],
            height: rect[3],
        }
    }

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

#[derive(Debug)]
struct FrameOutcome {
    requested: Frame,
    observed: Option<Frame>,
    confirmed: bool,
    changed: bool,
    mutation_errors: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameMutation {
    Position,
    Size,
}

// Position must precede size. On macOS Tahoe, writing AXPosition immediately
// after AXSize can silently restore the window's previous size even though both
// accessibility writes return success.
const FRAME_MUTATION_ORDER: [FrameMutation; 2] = [FrameMutation::Position, FrameMutation::Size];

const POSITION_ONLY: [FrameMutation; 1] = [FrameMutation::Position];
const SIZE_ONLY: [FrameMutation; 1] = [FrameMutation::Size];

fn corrective_mutations(requested: Frame, observed: Frame) -> &'static [FrameMutation] {
    const TOLERANCE: f64 = 2.0;
    match (
        requested.position_approximately_eq(observed, TOLERANCE),
        requested.size_approximately_eq(observed, TOLERANCE),
    ) {
        (true, true) => &[],
        (false, true) => &POSITION_ONLY,
        (true, false) => &SIZE_ONLY,
        (false, false) => &FRAME_MUTATION_ORDER,
    }
}

fn initial_mutations(
    requested: Frame,
    ax: Option<Frame>,
    window_server: Option<Frame>,
) -> &'static [FrameMutation] {
    const TOLERANCE: f64 = 2.0;
    // Stage Manager can report a thumbnail through WindowServer. AX keeps the
    // logical size, so a move of a fixed-size window can skip the AXSize write.
    let current = ax.filter(|frame| frame.is_valid()).or(window_server);
    if current.is_some_and(|frame| requested.size_approximately_eq(frame, TOLERANCE)) {
        &POSITION_ONLY
    } else {
        &FRAME_MUTATION_ORDER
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
    fn new(now: Instant, mutations: usize) -> Self {
        Self {
            deadline: now + FRAME_SETTLE,
            next_correction: now + FRAME_TICK,
            corrections: 0,
            can_roll_back: mutations > 1,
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

/// True when the tool targets a window in the driver's own process.
///
/// AX writes to same-process windows run inline on the calling thread instead
/// of IPC to the target's main thread. `mutate_and_verify` runs on a tokio
/// `spawn_blocking` worker, so writing `AXPosition`/`AXSize` on our own window
/// trips AppKit's main-thread assertion and takes the daemon down (see #4323).
/// Refusing is consistent with pre-0.30.3 behavior, which rejected these
/// windows via the then-unconditional settable-`AXSize` check.
fn is_self_process_target(pid: u32) -> bool {
    pid == std::process::id()
}

fn mutate_and_verify(input: &SetWindowFrameInput) -> Result<FrameOutcome, String> {
    if !crate::virtual_display::has_displays() {
        return apply_frame(input, Operation::Direct);
    }
    apply_frame(input, Operation::Move(&mut parking::lock()))
}

enum Operation<'a> {
    Direct,
    Move(&'a mut parking::Journal),
    Restore(
        &'a parking::Parked,
        Option<&'a crate::virtual_display::DisplayInfo>,
    ),
}

fn apply_frame(
    input: &SetWindowFrameInput,
    mut operation: Operation<'_>,
) -> Result<FrameOutcome, String> {
    use crate::ax::bindings::{copy_bool_attr, perform_action, set_bool_attr};
    use crate::{
        ax::bindings::{
            element_screen_rect, is_attribute_settable, kAXErrorSuccess, set_point_attr,
            set_size_attr, window_of_app, Ax,
        },
        windows::WindowOwner,
    };

    let pid = i32::try_from(input.pid)
        .map_err(|_| format!("pid {} is out of range on macOS", input.pid))?;
    let window_id = u32::try_from(input.window_id)
        .map_err(|_| format!("window_id {} is out of range on macOS", input.window_id))?;
    let requested = Frame::from_input(input);
    if !requested.is_valid() {
        return Err("x/y must be finite and width/height must be finite positive numbers".into());
    }

    // Same-process AX writes run inline on this `spawn_blocking` worker thread,
    // tripping AppKit's main-thread assertion (SIGTRAP, daemon down). Refuse
    // before touching WindowServer/AX state.
    if is_self_process_target(input.pid) {
        return Err(format!(
            "refusing to move window_id {window_id} in the driver's own process (pid {}): AppKit window writes must run on the main thread",
            input.pid
        ));
    }

    match crate::windows::resolve_window_owner(pid, window_id) {
        WindowOwner::SamePid => {}
        WindowOwner::ForeignPid {
            owner_pid,
            owner_app_name,
        } => {
            return Err(format!(
                "window_id {window_id} belongs to pid {owner_pid} ({owner_app_name}), not pid {pid}"
            ));
        }
        WindowOwner::Unknown => {
            return Err(format!(
                "window_id {window_id} is closed, stale, or unknown to WindowServer"
            ));
        }
    }

    unsafe {
        let app = Ax::app_within(pid, 2.0)
            .ok_or_else(|| format!("could not create an accessibility element for pid {pid}"))?;
        let window = window_of_app(*app, pid, window_id).ok_or_else(|| {
            format!(
                "window_id {window_id} belongs to pid {pid} in WindowServer but has no matching AXWindow"
            )
        })?;
        window.set_timeout(2.0);
        let target = *window;
        let before = window_server_frame(window_id);
        let logical = element_screen_rect(target).map(Frame::from_ax);
        // On a smaller fallback display even a fixed-size window can
        // return its title bar to the visible area. Keep explicit resize
        // requests strict and adjust only automatic restoration.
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
        let mutations = initial_mutations(requested, logical, before);
        if !is_attribute_settable(target, "AXPosition") {
            return Err(format!(
                "window_id {window_id} does not expose a settable AXPosition"
            ));
        }
        if mutations.contains(&FrameMutation::Size) && !is_attribute_settable(target, "AXSize") {
            return Err(format!(
                "window_id {window_id} does not expose a settable AXSize"
            ));
        }
        let before = before.ok_or_else(|| {
            format!("could not read the current WindowServer frame of window_id {window_id}")
        })?;
        let current = logical.filter(|f| f.is_valid()).unwrap_or(before);
        let minimized = if matches!(operation, Operation::Direct) {
            None
        } else {
            copy_bool_attr(target, "AXMinimized")
        };
        let pending = match &mut operation {
            Operation::Direct => None,
            Operation::Move(journal) => journal.prepare(
                input,
                current,
                minimized,
                before.is_thumbnail_of(current),
                !is_attribute_settable(target, "AXSize"),
            )?,
            Operation::Restore(_, Some(display)) if !parking::overlaps(display, current) => {
                return Err("window already moved off the agent display".into());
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
        let apply_mutations = |mutations: &[FrameMutation]| {
            let mut errors = Vec::new();
            for mutation in mutations {
                let (attribute, error) = match mutation {
                    FrameMutation::Position => (
                        "AXPosition",
                        set_point_attr(target, "AXPosition", requested.x, requested.y),
                    ),
                    FrameMutation::Size => (
                        "AXSize",
                        set_size_attr(target, "AXSize", requested.width, requested.height),
                    ),
                };
                if error != kAXErrorSuccess {
                    errors.push(format!("{attribute} was rejected with AXError {error}"));
                }
            }
            errors
        };
        mutation_errors.extend(apply_mutations(mutations));

        let mut observed = None;
        let mut settle = FrameSettle::new(Instant::now(), mutations.len());
        loop {
            // Confirmation comes from WindowServer, not the AX values written
            // above. This is also the coordinate source exposed by list_windows.
            let frame = window_server_frame(window_id);
            observed = frame.or(observed);
            let matches = frame.is_some_and(|frame| frame.approximately_eq(requested, 2.0));
            let next = settle.next(Instant::now(), matches);
            // Tahoe can settle either mutation while rolling the other one
            // back. Correct only the component that still differs so the two
            // writes converge instead of continually undoing each other.
            if next.correct {
                if let Some(rect) = element_screen_rect(target) {
                    let corrections = corrective_mutations(requested, Frame::from_ax(rect));
                    mutation_errors.extend(apply_mutations(corrections));
                }
            }
            let Some(until) = next.wait_until else {
                break;
            };
            // The window's own move and resize events wake the next read.
            desktop().changed_after(epoch, until);
            epoch = desktop().snapshot().epoch;
        }
        let confirmed = observed.is_some_and(|frame| frame.approximately_eq(requested, 2.0));
        let changed = observed.is_some_and(|frame| !frame.approximately_eq(before, 2.0));
        let settled = || {
            element_screen_rect(target)
                .map(Frame::from_ax)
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
                    && settled().is_some_and(|f| f.approximately_eq(requested, 2.0))
                {
                    // Stage Manager is showing a scaled down copy of a formerly full window.
                    crate::input::skylight::invalidate_primed_key_windows_for_pid(pid);
                    perform_action(target, "AXRaise");
                    crate::input::skylight::invalidate_primed_key_windows_for_pid(pid);
                }
            }
        }
        Ok(FrameOutcome {
            requested,
            observed,
            confirmed,
            changed,
            mutation_errors,
        })
    }
}

fn readback(outcome: FrameOutcome) -> cua_driver_core::os_backend::FrameReadback {
    FrameReadback {
        transport: ActionTransport::MacosAxWindowFrame,
        confirmed: outcome.confirmed,
        changed: outcome.changed,
        evidence: outcome.observed.map(|_| {
            if outcome.confirmed {
                "WindowServer matched the requested frame within 2 points"
            } else {
                "WindowServer returned a frame that did not match the request"
            }
        }),
        detail: format!(
            "requested={:?} observed={:?} mutation_errors={:?}",
            outcome.requested, outcome.observed, outcome.mutation_errors,
        ),
    }
}

use cua_driver_core::{action_record::ActionTransport, os_backend::FrameReadback};
pub(super) fn set_frame(
    input: cua_driver_contract::SetWindowFrameInput,
) -> Result<FrameReadback, String> {
    mutate_and_verify(&input).map(readback)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_that_matches_ends_the_wait_and_two_written_components_must_hold() {
        let start = Instant::now();
        let mut one = FrameSettle::new(start, 1);
        assert!(one.next(start, true).wait_until.is_none());

        let mut two = FrameSettle::new(start, 2);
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
        let mut settle = FrameSettle::new(start, 2);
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

    #[test]
    fn frame_validation_rejects_non_positive_or_non_finite_size() {
        assert!(Frame {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 600.0,
        }
        .is_valid());
        assert!(!Frame {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 600.0,
        }
        .is_valid());
        assert!(!Frame {
            x: f64::NAN,
            y: 0.0,
            width: 800.0,
            height: 600.0,
        }
        .is_valid());
    }

    #[test]
    fn frame_readback_uses_small_platform_tolerance() {
        let requested = Frame {
            x: 10.0,
            y: 20.0,
            width: 800.0,
            height: 600.0,
        };
        assert!(requested.approximately_eq(
            Frame {
                x: 11.5,
                y: 19.0,
                width: 799.0,
                height: 601.0,
            },
            2.0
        ));
        assert!(!requested.approximately_eq(
            Frame {
                x: 13.0,
                ..requested
            },
            2.0
        ));
    }

    #[test]
    fn initial_pass_writes_the_size_only_when_it_changes() {
        let current = Frame {
            x: 414.0,
            y: 560.0,
            width: 230.0,
            height: 408.0,
        };
        assert_eq!(
            initial_mutations(
                Frame {
                    x: 454.0,
                    y: 600.0,
                    ..current
                },
                Some(current),
                Some(current),
            ),
            &POSITION_ONLY
        );
        assert_eq!(
            initial_mutations(
                Frame {
                    width: 500.0,
                    ..current
                },
                Some(current),
                Some(current),
            ),
            &FRAME_MUTATION_ORDER
        );
    }

    #[test]
    fn a_stage_manager_strip_thumbnail_does_not_turn_a_move_into_a_resize() {
        // Calculator in the Stage Manager strip: AX keeps the logical
        // 230 x 408 window, WindowServer reports the 44 x 104 thumbnail.
        let logical = Frame {
            x: 414.0,
            y: 560.0,
            width: 230.0,
            height: 408.0,
        };
        let thumbnail = Frame {
            x: 3381.0,
            y: 1123.0,
            width: 44.0,
            height: 104.0,
        };
        assert!(thumbnail.is_thumbnail_of(logical));
        assert!(!Frame {
            width: 229.,
            height: 407.,
            ..logical
        }
        .is_thumbnail_of(logical));
        let move_to_agent_display = Frame {
            x: -1100.0,
            y: 150.0,
            ..logical
        };
        assert_eq!(
            initial_mutations(move_to_agent_display, Some(logical), Some(thumbnail)),
            &POSITION_ONLY
        );
    }

    #[test]
    fn initial_pass_falls_back_to_window_server_without_a_usable_ax_frame() {
        let window_server = Frame {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 600.0,
        };
        let empty_ax = Frame {
            width: 0.0,
            ..window_server
        };
        for ax in [None, Some(empty_ax)] {
            assert_eq!(
                initial_mutations(window_server, ax, Some(window_server)),
                &POSITION_ONLY
            );
        }
        assert_eq!(
            initial_mutations(window_server, None, None),
            &FRAME_MUTATION_ORDER
        );
    }

    #[test]
    fn corrective_pass_updates_only_the_component_that_did_not_settle() {
        let requested = Frame {
            x: 10.0,
            y: 20.0,
            width: 800.0,
            height: 600.0,
        };
        assert_eq!(
            corrective_mutations(
                requested,
                Frame {
                    x: 30.0,
                    y: 40.0,
                    ..requested
                }
            ),
            &POSITION_ONLY
        );
        assert_eq!(
            corrective_mutations(
                requested,
                Frame {
                    width: 900.0,
                    height: 700.0,
                    ..requested
                }
            ),
            &SIZE_ONLY
        );
    }

    #[test]
    fn self_process_target_matches_only_the_driver_pid() {
        let own = std::process::id();
        assert!(is_self_process_target(own));
        assert!(!is_self_process_target(own.wrapping_add(1)));
    }

    #[test]
    fn set_window_frame_refuses_windows_in_the_driver_process() {
        // Must fail before any WindowServer/AX access, so this runs without
        // Accessibility permissions or a visible window.
        let input = SetWindowFrameInput {
            pid: std::process::id(),
            window_id: 1,
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 600.0,
            session: None,
        };
        let error = mutate_and_verify(&input).expect_err("own-process target must be refused");
        assert!(
            error.contains("own process"),
            "unexpected refusal message: {error}"
        );
    }

    #[test]
    fn missing_frame_readback_is_unverifiable_without_fabricated_evidence() {
        let frame = Frame {
            x: 10.0,
            y: 20.0,
            width: 800.0,
            height: 600.0,
        };
        let record = readback(FrameOutcome {
            requested: frame,
            observed: None,
            confirmed: false,
            changed: false,
            mutation_errors: vec!["AXPosition timed out".into()],
        })
        .record();
        let projection = record.public_result().expect("valid projection");
        assert_eq!(
            projection.effect,
            cua_driver_core::action_record::ActionEffect::Unverifiable
        );
        assert_eq!(projection.evidence, None);
    }
}

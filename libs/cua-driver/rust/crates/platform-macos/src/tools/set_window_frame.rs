// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use core_foundation::base::{CFRelease, CFTypeRef};
use cua_driver_contract::SetWindowFrameInput;
use cua_driver_core::{
    action_record::{
        effect_from_value_readback, ActionEvidence, ActionExecutionRecord, ActionTransport,
        ActualDelivery, EvidenceKind, RequestedDelivery,
    },
    desktop_state::{spawn_blocking_unleased, Dispatch},
    protocol::ToolResult,
    tool::{Tool, ToolDef},
};
use serde_json::Value;

pub(crate) mod parking;

pub struct SetWindowFrameTool;

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| {
        let contract = cua_driver_contract::tool_contract("set_window_frame")
            .expect("set_window_frame contract");
        ToolDef {
            name: contract.name,
            description: contract.description,
            input_schema: contract.input_schema,
            read_only: contract.annotations.read_only,
            destructive: contract.annotations.destructive,
            idempotent: contract.annotations.idempotent,
            open_world: contract.annotations.open_world,
        }
    })
}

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
            ax_get_window_id, copy_ax_windows_including, element_screen_rect,
            is_attribute_settable, kAXErrorSuccess, set_point_attr, set_size_attr,
            AXUIElementCreateApplication, AXUIElementSetMessagingTimeout,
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
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return Err(format!(
                "could not create an accessibility element for pid {pid}"
            ));
        }
        AXUIElementSetMessagingTimeout(app, 2.0);
        let windows = copy_ax_windows_including(app, pid, window_id);
        let target = windows
            .iter()
            .copied()
            .find(|window| ax_get_window_id(*window) == Some(window_id));

        let result = if let Some(target) = target {
            AXUIElementSetMessagingTimeout(target, 2.0);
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
                Err(format!(
                    "window_id {window_id} does not expose a settable AXPosition"
                ))
            } else if mutations.contains(&FrameMutation::Size)
                && !is_attribute_settable(target, "AXSize")
            {
                Err(format!(
                    "window_id {window_id} does not expose a settable AXSize"
                ))
            } else {
                let before = before.ok_or_else(|| {
                    format!(
                        "could not read the current WindowServer frame of window_id {window_id}"
                    )
                });
                // Putting a parked window back is cleanup: a double Escape
                // does not hold it back.
                let restoring = matches!(operation, Operation::Restore(..));
                let may_write = || {
                    if restoring {
                        return Ok(());
                    }
                    Dispatch::current()
                        .check_abort()
                        .map_err(|stopped| stopped.to_string())
                };
                before.and_then(|before| {
                    may_write()?;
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
                        Operation::Restore(_, Some(display))
                            if !parking::overlaps(display, current) =>
                        {
                            return Err("window already moved off the agent display".into());
                        }
                        Operation::Restore(..) => {
                            if minimized == Some(true) {
                                set_bool_attr(target, "AXMinimized", false);
                            }
                            None
                        }
                    };
                    let mut mutation_errors = Vec::new();
                    let apply_mutations = |mutations: &[FrameMutation]| {
                        let mut errors = Vec::new();
                        for mutation in mutations {
                            if let Err(stopped) = may_write() {
                                errors.push(stopped);
                                break;
                            }
                            let (attribute, error) = match mutation {
                                FrameMutation::Position => (
                                    "AXPosition",
                                    set_point_attr(target, "AXPosition", requested.x, requested.y),
                                ),
                                FrameMutation::Size => (
                                    "AXSize",
                                    set_size_attr(
                                        target,
                                        "AXSize",
                                        requested.width,
                                        requested.height,
                                    ),
                                ),
                            };
                            if error != kAXErrorSuccess {
                                errors
                                    .push(format!("{attribute} was rejected with AXError {error}"));
                            }
                        }
                        errors
                    };
                    mutation_errors.extend(apply_mutations(mutations));

                    let mut observed = None;
                    for attempt in 0..20 {
                        let stopped = may_write().is_err();
                        std::thread::sleep(std::time::Duration::from_millis(50));

                        // Tahoe can settle either mutation while rolling the other one
                        // back. Correct only the component that still differs so the two
                        // writes converge instead of continually undoing each other.
                        if attempt < 6 && !stopped {
                            if let Some(rect) = element_screen_rect(target) {
                                let corrections =
                                    corrective_mutations(requested, Frame::from_ax(rect));
                                mutation_errors.extend(apply_mutations(corrections));
                            }
                        }

                        // Confirmation comes from WindowServer, not the AX values written
                        // above. This is also the coordinate source exposed by list_windows.
                        if let Some(frame) = window_server_frame(window_id) {
                            observed = Some(frame);
                            if frame.approximately_eq(requested, 2.0) {
                                break;
                            }
                        }
                    }
                    let confirmed =
                        observed.is_some_and(|frame| frame.approximately_eq(requested, 2.0));
                    let changed =
                        observed.is_some_and(|frame| !frame.approximately_eq(before, 2.0));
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
                                set_bool_attr(target, "AXMinimized", true);
                            } else if !entry.thumbnail
                                && observed.is_some_and(|f| f.is_thumbnail_of(requested))
                                && settled().is_some_and(|f| f.approximately_eq(requested, 2.0))
                            {
                                // Stage Manager is showing a scaled down copy of a formerly full window.
                                perform_action(target, "AXRaise");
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
                })
            }
        } else {
            Err(format!(
                "window_id {window_id} belongs to pid {pid} in WindowServer but has no matching AXWindow"
            ))
        };

        for window in windows {
            CFRelease(window as CFTypeRef);
        }
        CFRelease(app as CFTypeRef);
        result
    }
}

fn action_record(outcome: &FrameOutcome) -> ActionExecutionRecord {
    let effect = effect_from_value_readback(
        outcome.confirmed,
        outcome.changed,
        outcome.observed.is_some(),
    );
    let mut builder = ActionExecutionRecord::builder(
        effect,
        ActionTransport::MacosAxWindowFrame,
        RequestedDelivery::NotApplicable,
    )
    .actual_delivery(ActualDelivery::NotApplicable)
    .detail(format!(
        "requested={:?} observed={:?} mutation_errors={:?}",
        outcome.requested, outcome.observed, outcome.mutation_errors,
    ));
    if outcome.observed.is_some() {
        builder = builder.evidence(ActionEvidence {
            kind: EvidenceKind::ValueReadback,
            detail: if outcome.confirmed {
                "WindowServer matched the requested frame within 2 points".into()
            } else {
                "WindowServer returned a frame that did not match the request".into()
            },
        });
    }
    builder.build().expect("set_window_frame record is valid")
}

#[async_trait]
impl Tool for SetWindowFrameTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let input: SetWindowFrameInput =
            match cua_driver_core::tool_args::parse_typed_input("set_window_frame", args) {
                Ok(input) => input,
                Err(result) => return result,
            };
        let outcome = match spawn_blocking_unleased(move || mutate_and_verify(&input)).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(error)) => return ToolResult::error(format!("set_window_frame: {error}")),
            Err(error) => {
                return ToolResult::error(format!(
                    "set_window_frame: blocking task failed: {error}"
                ));
            }
        };
        ToolResult::text(if outcome.confirmed {
            "Set and verified the requested window frame."
        } else if outcome.observed.is_none() {
            "The native window mutation was attempted, but its resulting frame could not be read back."
        } else {
            "The window frame did not settle at the requested geometry."
        })
        .with_action_record(action_record(&outcome))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let record = action_record(&FrameOutcome {
            requested: frame,
            observed: None,
            confirmed: false,
            changed: false,
            mutation_errors: vec!["AXPosition timed out".into()],
        });
        let projection = record.stable_projection().expect("valid projection");
        assert_eq!(
            projection.effect,
            cua_driver_core::action_record::ActionEffect::Unverifiable
        );
        assert_eq!(projection.evidence, None);
    }
}

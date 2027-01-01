// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `set_window_frame`: write a window's rectangle and say what the window
//! system then reports.

use crate::{
    action_record::{
        ActionEffect, ActionEvidence, ActionExecutionRecord, ActionTransport, ActualDelivery,
        EvidenceKind, RequestedDelivery,
    },
    os::{Os, Pid, Refusal, RefusalCode, WindowId, WindowTarget},
};
use cua_driver_contract::SetWindowFrameInput;

/// `[x, y, width, height]` in the units `list_windows` reports.
pub type Rect = [f64; 4];

/// What the window system reported around the write.
#[derive(Debug)]
pub struct FrameReadback {
    /// The rectangle asked for, as the window system takes it.
    pub requested: Rect,
    pub before: Option<Rect>,
    /// The last one read after the write.
    pub after: Option<Rect>,
    /// How far apart two readings of the same rectangle may lie.
    pub tolerance: f64,
    /// Errors the window system reported during the write.
    pub errors: Vec<String>,
}

impl FrameReadback {
    fn after_matches(&self, frame: Rect) -> bool {
        self.after.is_some_and(|after| {
            after
                .into_iter()
                .zip(frame)
                .all(|(a, b)| (a - b).abs() <= self.tolerance)
        })
    }

    fn matches_requested(&self) -> bool {
        self.after_matches(self.requested)
    }

    fn effect(&self) -> ActionEffect {
        if self.errors.is_empty() && self.matches_requested() {
            ActionEffect::Confirmed
        } else if self.before.is_some_and(|before| self.after_matches(before)) {
            ActionEffect::SuspectedNoop
        } else {
            ActionEffect::Unverifiable
        }
    }

    fn record(&self, transport: ActionTransport) -> ActionExecutionRecord {
        let effect = self.effect();
        let mut record =
            ActionExecutionRecord::builder(effect, transport, RequestedDelivery::NotApplicable)
                .actual_delivery(ActualDelivery::NotApplicable)
                .detail(format!(
                    "requested={:?} observed={:?} errors={:?}",
                    self.requested, self.after, self.errors
                ));
        if self.after.is_some() {
            let detail = if effect == ActionEffect::Confirmed {
                "the window system reports the requested frame"
            } else if self.errors.is_empty() {
                "the window system reports another frame"
            } else if self.matches_requested() {
                "the window system reported a frame write error, though readback matches the \
                 requested frame"
            } else {
                "the window system reported a frame write error"
            };
            record = record.evidence(ActionEvidence {
                kind: EvidenceKind::ValueReadback,
                detail: detail.into(),
            });
        }
        record.build().expect("set_window_frame record is valid")
    }
}

/// `frame` in whole pixels, for window systems that take nothing finer.
pub fn whole_pixels([x, y, width, height]: Rect) -> Result<[i32; 4], Refusal> {
    let whole = |name, value: f64, least: i32| {
        let rounded = value.round();
        let fits = (f64::from(least)..=f64::from(i32::MAX)).contains(&rounded);
        fits.then_some(rounded as i32).ok_or_else(|| {
            let detail = format!("{name} is outside the range of the window system");
            Refusal::new(RefusalCode::InvalidArguments, detail)
        })
    };
    Ok([
        whole("x", x, i32::MIN)?,
        whole("y", y, i32::MIN)?,
        whole("width", width, 1)?,
        whole("height", height, 1)?,
    ])
}

pub(crate) async fn set_frame<B: Os>(
    os: &B,
    input: SetWindowFrameInput,
) -> Result<(&'static str, ActionExecutionRecord), Refusal> {
    let frame = [input.x, input.y, input.width, input.height];
    if !frame.iter().all(|value| value.is_finite()) || input.width <= 0.0 || input.height <= 0.0 {
        return Err(Refusal::new(
            RefusalCode::InvalidArguments,
            "x and y must be finite, and width and height finite and positive",
        ));
    }
    let target = WindowTarget {
        pid: Pid(input.pid),
        window: WindowId(input.window_id),
    };
    let route = os.frame_route();
    let os = os.clone();
    let write = move || {
        let window = os.verify_window(target)?;
        os.set_frame(&window, frame)
    };
    let readback = crate::desktop_state::spawn_blocking(write)
        .await
        .map_err(Refusal::task)?
        .map_err(|refusal| refusal.target(input.pid, input.window_id))?;
    Ok((frame_summary(&readback), readback.record(route)))
}

fn frame_summary(readback: &FrameReadback) -> &'static str {
    match (readback.effect(), readback.after) {
        (ActionEffect::Confirmed, _) => "Set and verified the requested window frame.",
        (_, None) => {
            "The native window mutation was attempted, but its resulting frame could not be read \
             back."
        }
        _ if !readback.errors.is_empty() && readback.matches_requested() => {
            "The window system reported a frame write error, though the readback matches the \
             requested geometry."
        }
        _ => "The window frame did not settle at the requested geometry.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_readback_never_claims_unobserved_success() {
        let asked = [10.0, 20.0, 800.0, 600.0];
        let near = [11.5, 20.0, 800.0, 601.0];
        let old = [0.0, 0.0, 500.0, 400.0];
        let other = [0.0, 0.0, 640.0, 480.0];
        for (before, after, effect, evidence) in [
            (Some(old), Some(near), ActionEffect::Confirmed, true),
            (Some(near), Some(asked), ActionEffect::Confirmed, true),
            (Some(old), Some(other), ActionEffect::Unverifiable, true),
            (Some(old), Some(old), ActionEffect::SuspectedNoop, true),
            (None, Some(old), ActionEffect::Unverifiable, true),
            (Some(old), None, ActionEffect::Unverifiable, false),
        ] {
            let readback = FrameReadback {
                requested: asked,
                before,
                after,
                tolerance: 2.0,
                errors: Vec::new(),
            };
            let record = readback.record(ActionTransport::MacosAxWindowFrame);
            assert_eq!(record.effect, effect, "{before:?} {after:?}");
            if effect == ActionEffect::Confirmed {
                assert_eq!(
                    frame_summary(&readback),
                    "Set and verified the requested window frame."
                );
            }
            let shown = record.public_result().unwrap().evidence;
            assert_eq!(shown.is_some(), evidence, "{before:?} {after:?}");
        }
    }

    #[test]
    fn a_frame_readback_with_errors_never_claims_confirmed() {
        use ActionEffect::{SuspectedNoop, Unverifiable};

        let asked = [10.0, 20.0, 800.0, 600.0];
        let near = [11.5, 20.0, 800.0, 601.0];
        let old = [0.0, 0.0, 500.0, 400.0];
        let other = [0.0, 0.0, 640.0, 480.0];
        let matching = (
            "The window system reported a frame write error, though the readback matches the \
             requested geometry.",
            Some(
                "the window system reported a frame write error, though readback matches the \
                 requested frame",
            ),
        );
        let different = (
            "The window frame did not settle at the requested geometry.",
            Some("the window system reported a frame write error"),
        );
        let missing = (
            "The native window mutation was attempted, but its resulting frame could not be read \
             back.",
            None,
        );
        for (before, after, tolerance, expected, (summary, detail)) in [
            (Some(asked), Some(asked), 0.0, SuspectedNoop, matching),
            (Some(old), Some(asked), 0.0, Unverifiable, matching),
            (Some(old), Some(near), 2.0, Unverifiable, matching),
            (Some(old), Some(near), 0.0, Unverifiable, different),
            (None, Some(asked), 0.0, Unverifiable, matching),
            (Some(old), Some(old), 0.0, SuspectedNoop, different),
            (Some(old), Some(other), 0.0, Unverifiable, different),
            (Some(old), None, 0.0, Unverifiable, missing),
        ] {
            let readback = FrameReadback {
                requested: asked,
                before,
                after,
                tolerance,
                errors: vec!["write rejected".into()],
            };
            let record = readback.record(ActionTransport::LinuxWaylandShellHelper);
            assert_eq!(record.effect, expected, "{before:?} {after:?}");
            assert_eq!(record.transport, ActionTransport::LinuxWaylandShellHelper);
            assert_eq!(frame_summary(&readback), summary, "{before:?} {after:?}");
            let result = record.public_result().unwrap();
            assert_eq!(result.route, cua_driver_contract::ActionRoute::SystemApi);
            assert_eq!(
                result.evidence,
                detail.map(|text| vec![cua_driver_contract::ActionEvidence {
                    kind: cua_driver_contract::ActionEvidenceKind::ValueReadback,
                    detail: Some(text.into()),
                }]),
                "{before:?} {after:?}"
            );
        }
    }

    #[test]
    fn whole_pixels_round_and_name_the_value_that_does_not_fit() {
        assert_eq!(
            whole_pixels([-0.4, 7.5, 1.4, 600.0]).unwrap(),
            [0, 8, 1, 600]
        );
        for (frame, name) in [
            ([1e10, 0.0, 9.0, 9.0], "x"),
            ([0.0, -1e10, 9.0, 9.0], "y"),
            ([0.0, 0.0, 0.4, 9.0], "width"),
            ([0.0, 0.0, 9.0, 1e10], "height"),
        ] {
            let refused = whole_pixels(frame).unwrap_err().to_string();
            assert!(
                refused.contains(&format!(": {name} is outside")),
                "{refused}"
            );
        }
    }
}

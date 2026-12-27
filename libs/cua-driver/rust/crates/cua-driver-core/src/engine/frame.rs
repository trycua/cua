// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `set_window_frame`: write a window's rectangle and say what the window
//! system then reports.

use crate::{
    action_record::{
        ActionEffect, ActionEvidence, ActionExecutionRecord, ActionTransport, ActualDelivery,
        EvidenceKind, RequestedDelivery,
    },
    os_backend::{OsBackend, Pid, Refusal, WindowFault, WindowId, WindowTarget},
    protocol::ToolResult,
};
use cua_driver_contract::{Platform, SetWindowFrameInput};

/// `[x, y, width, height]` in the units `list_windows` reports.
pub type Rect = [f64; 4];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FramePart {
    Position,
    Size,
}

/// Why a window's rectangle was not written.
#[derive(Debug, PartialEq, Eq)]
pub enum FrameFault {
    Window(WindowFault),
    /// No protocol of the session lets one client place another's window.
    Unsupported,
    /// A value that the window system's coordinates can't hold.
    OutOfRange(&'static str),
    /// The driver's own window: its main thread alone may write it.
    OwnWindow,
    Minimized,
    Maximized,
    /// The app does not let anyone set this part.
    Fixed(FramePart),
    Failed(String),
}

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
    /// Writes the OS turned down.
    pub errors: Vec<String>,
}

impl FrameReadback {
    fn effect(&self) -> ActionEffect {
        let same = |a: Rect, b: Rect| {
            a.iter()
                .zip(b)
                .all(|(a, b)| (a - b).abs() <= self.tolerance)
        };
        match self.after {
            Some(after) if same(after, self.requested) => ActionEffect::Confirmed,
            // A readback that shows no change is stronger evidence of a no-op
            // than of an unknown outcome.
            Some(after) if self.before.is_some_and(|before| same(before, after)) => {
                ActionEffect::SuspectedNoop
            }
            _ => ActionEffect::Unverifiable,
        }
    }

    fn record(&self, platform: Platform) -> ActionExecutionRecord {
        let transport = match platform {
            Platform::Linux => ActionTransport::LinuxX11ConfigureWindow,
            Platform::Macos => ActionTransport::MacosAxWindowFrame,
            Platform::Windows => ActionTransport::WindowsSetWindowPos,
        };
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
            } else {
                "the window system reports another frame"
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
pub fn whole_pixels([x, y, width, height]: Rect) -> Result<[i32; 4], FrameFault> {
    let whole = |name, value: f64, least: i32| {
        let rounded = value.round();
        let fits = (f64::from(least)..=f64::from(i32::MAX)).contains(&rounded);
        fits.then_some(rounded as i32)
            .ok_or(FrameFault::OutOfRange(name))
    };
    Ok([
        whole("x", x, i32::MIN)?,
        whole("y", y, i32::MIN)?,
        whole("width", width, 1)?,
        whole("height", height, 1)?,
    ])
}

pub(crate) async fn set_frame<B: OsBackend>(
    os: &B,
    input: SetWindowFrameInput,
) -> Result<ToolResult, Refusal> {
    let frame = [input.x, input.y, input.width, input.height];
    if !frame.iter().all(|value| value.is_finite()) || input.width <= 0.0 || input.height <= 0.0 {
        return Err(Refusal::failed(
            "set_window_frame: x/y must be finite and width/height must be finite positive numbers",
        ));
    }
    let target = WindowTarget {
        pid: Pid(input.pid),
        window: WindowId(input.window_id),
    };
    let os = os.clone();
    let write = move || {
        let window = os.verify_window(target).map_err(FrameFault::Window)?;
        os.set_frame(&window, frame)
    };
    let readback = crate::desktop_state::spawn_blocking(write)
        .await
        .map_err(Refusal::task)?
        .map_err(|fault| Refusal::Frame {
            target: (input.pid, Some(input.window_id)),
            fault,
        })?;
    let text = match (readback.effect(), readback.after) {
        (ActionEffect::Confirmed, _) => "Set and verified the requested window frame.",
        (_, None) => {
            "The native window mutation was attempted, but its resulting frame could not be read \
             back."
        }
        _ => "The window frame did not settle at the requested geometry.",
    };
    Ok(ToolResult::text(text).with_action_record(readback.record(B::PLATFORM)))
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
            let record = readback.record(Platform::Macos);
            assert_eq!(record.effect, effect, "{before:?} {after:?}");
            let shown = record.public_result().unwrap().evidence;
            assert_eq!(shown.is_some(), evidence, "{before:?} {after:?}");
        }
    }

    #[test]
    fn whole_pixels_round_and_name_the_value_that_does_not_fit() {
        assert_eq!(whole_pixels([-0.4, 7.5, 1.4, 600.0]), Ok([0, 8, 1, 600]));
        for (frame, name) in [
            ([1e10, 0.0, 9.0, 9.0], "x"),
            ([0.0, -1e10, 9.0, 9.0], "y"),
            ([0.0, 0.0, 0.4, 9.0], "width"),
            ([0.0, 0.0, 9.0, 1e10], "height"),
        ] {
            assert_eq!(whole_pixels(frame), Err(FrameFault::OutOfRange(name)));
        }
    }
}

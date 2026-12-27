// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Why native code did not do what a call asked. Native code names the reason
//! and the evidence. Core turns it into a tool result, so each reason has one
//! envelope.

use super::{
    ActivateFault, Blocked, Caution, FocusGuardReport, FrameFault, InputFault, KillFault,
    LaunchFault, PixelPoint, ShotFault, WindowFault, Withheld,
};
use crate::{
    action_record::ActionExecutionRecord, observations::ObservationRefusal, protocol::ToolResult,
};

#[derive(Debug, thiserror::Error)]
pub enum Refusal {
    /// The token or screenshot behind the call is not one it can act on.
    #[error(transparent)]
    Stale(#[from] ObservationRefusal),
    /// The window a read named can't be read.
    #[error("{}", crate::wire::window_fault(*.target, .fault).0)]
    Window {
        /// The pid and the window the call named.
        target: (u32, Option<u64>),
        fault: WindowFault,
    },
    /// A window-local pixel has no proven place on the screen.
    #[error("{}", crate::wire::pixel_frame_fault(*.window, .fault).0)]
    PixelFrame { window: u64, fault: ShotFault },
    /// A process was not ended.
    #[error("{}", crate::wire::kill_fault(*.pid, .fault).0)]
    Kill { pid: u32, fault: KillFault },
    /// A window's rectangle was not written.
    #[error("{}", crate::wire::frame_fault(*.target, .fault).0)]
    Frame {
        /// The pid and the window the call named.
        target: (u32, Option<u64>),
        fault: FrameFault,
    },
    /// Nothing was brought to the front.
    #[error("{}", crate::wire::activate_fault(*.target, .fault).0)]
    Activate {
        /// The pid and the window the call named.
        target: (u32, Option<u64>),
        fault: ActivateFault,
    },
    /// Nothing was launched, or nothing shows that it was.
    #[error("{}", crate::wire::launch_fault(.fault).0)]
    Launch {
        fault: LaunchFault,
        /// What the attempt did to the user's focus, where that is watched.
        focus: Option<Box<FocusGuardReport>>,
    },
    /// Core stopped the call, or the desktop did.
    #[error("{}", crate::wire::withheld(.0).text)]
    Withheld(Withheld),
    /// Input did not go out, or did not all go out.
    #[error("{}", crate::wire::input_fault(&.0.fault).text)]
    Input(Box<Blocked>),
    /// It was tried and failed. The message is the whole answer.
    #[error(transparent)]
    Failed(#[from] anyhow::Error),
}

impl Refusal {
    /// A failure whose message is the whole answer.
    pub fn failed(message: impl Into<String>) -> Self {
        Self::Failed(anyhow::Error::msg(message.into()))
    }

    /// A worker that panicked or was cancelled.
    pub fn task(error: tokio::task::JoinError) -> Self {
        Self::failed(format!("Task error: {error}"))
    }

    /// Name the pixel a pointer action was aimed at.
    pub fn at(mut self, point: PixelPoint) -> Self {
        if let Self::Input(blocked) = &mut self {
            blocked.at = Some(point);
        }
        self
    }

    /// Say this beside the refusal.
    pub fn beside(mut self, caution: Caution) -> Self {
        if let Self::Input(blocked) = &mut self {
            blocked.caution = Some(caution);
        }
        self
    }

    /// Some of the input went out first: `record` is what the recording keeps
    /// of it.
    pub fn after(mut self, record: ActionExecutionRecord) -> Self {
        if let Self::Input(blocked) = &mut self {
            blocked.sent = Some(Box::new(record));
        }
        self
    }

    /// The fault, when input was in the way.
    pub fn fault(&self) -> Option<&InputFault> {
        match self {
            Self::Input(blocked) => Some(&blocked.fault),
            _ => None,
        }
    }

    /// The published reason, if this refusal has one.
    pub fn code(&self) -> Option<String> {
        let words = match self {
            Self::Input(blocked) => crate::wire::input_fault(&blocked.fault),
            Self::Withheld(why) => crate::wire::withheld(why),
            _ => return None,
        };
        let fields = words.fields;
        let code = fields["code"].as_str();
        code.or_else(|| fields["refusal"]["code"].as_str())
            .map(str::to_owned)
    }

    /// The object published beside the message.
    #[cfg(test)]
    pub(crate) fn fields(self) -> serde_json::Value {
        ToolResult::from(self)
            .structured_content
            .unwrap_or_default()
    }
}

impl From<Refusal> for ToolResult {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::Stale(refusal) => refusal.into(),
            Refusal::Window { target, fault } => {
                let (message, fields) = crate::wire::window_fault(target, &fault);
                ToolResult::error(message).with_structured(fields)
            }
            Refusal::PixelFrame { window, fault } => {
                let (message, fields) = crate::wire::pixel_frame_fault(window, &fault);
                ToolResult::error(message).with_structured(fields)
            }
            Refusal::Kill { pid, fault } => {
                let (message, fields) = crate::wire::kill_fault(pid, &fault);
                ToolResult::error(message).with_structured(fields)
            }
            Refusal::Frame { target, fault } => {
                let (message, fields) = crate::wire::frame_fault(target, &fault);
                ToolResult::error(message).with_structured(fields)
            }
            Refusal::Activate { target, fault } => {
                let (message, fields) = crate::wire::activate_fault(target, &fault);
                ToolResult::error(message).with_structured(fields)
            }
            Refusal::Launch { fault, focus } => {
                crate::wire::launch_refused(&fault, focus.as_deref())
            }
            Refusal::Withheld(why) => crate::wire::withheld(&why).into(),
            Refusal::Input(blocked) => crate::wire::blocked(*blocked),
            Refusal::Failed(error) => ToolResult::error(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        element_token::ResolvedElement,
        observations::Observations,
        os_backend::{Event, NoBackground},
        snapshot_test_support::Payload,
    };
    use serde_json::{json, Value};

    fn wire(refusal: impl Into<Refusal>) -> Value {
        serde_json::to_value(ToolResult::from(refusal.into())).unwrap()
    }

    #[test]
    fn a_background_refusal_is_recorded_as_a_refusal() {
        let refusal = Refusal::from(NoBackground::Modifiers {
            event: Event::Click,
        });
        assert_eq!(refusal.code().as_deref(), Some("background_unavailable"));
        let published = &wire(refusal)["structuredContent"];
        assert_eq!(published["effect"], "refused");
        assert_eq!(published["escalation"]["recommended"], "foreground");
        let record = ActionExecutionRecord::from_legacy(
            "press_key",
            &json!({"pid": 1, "window_id": 2, "key": "f5", "delivery_mode": "background"}),
            published,
        )
        .expect("a background refusal normalizes");
        let public = record.public_result().expect("a refusal projects");
        assert_eq!(public.effect, cua_driver_contract::ActionEffect::Refused);
        assert_eq!(
            public.error.map(|error| error.code),
            Some("background_unavailable".to_owned())
        );
    }

    /// The typed refusal and the one core writes itself are the same.
    #[test]
    fn a_stale_token_keeps_the_envelope_the_store_gives_it() {
        let store = Observations::<Payload>::new();
        let args = json!({"element_token": "s00000001:2"});
        let refused = |result: Result<ResolvedElement<usize>, ToolResult>| {
            serde_json::to_value(result.err().unwrap()).unwrap()
        };
        let expected = refused(store.resolve(42, &args));
        let typed = store.locate(42, &args).err().unwrap();
        assert_eq!(
            expected["structuredContent"]["refusal"]["code"],
            "stale_element_token"
        );
        assert_eq!(typed.to_string(), expected["content"][0]["text"]);
        assert_eq!(wire(typed), expected);
    }

    #[test]
    fn a_refused_point_shows_both_frames_and_what_to_restore() {
        let refusal = Refusal::from(InputFault::FocusUnconfirmed {
            detail: "Not sent.".into(),
        })
        .at(PixelPoint {
            window: (1, 2),
            screen: Some((3, 4)),
        })
        .beside(Caution::Cleanup("the pointer stayed".into()));
        let shown = wire(refusal);
        assert_eq!(
            shown["content"][0]["text"],
            "Not sent. [window_point=(1, 2) screen_point=(3, 4)]"
        );
        assert_eq!(shown["content"][1]["text"], "Warning: the pointer stayed.");
        assert_eq!(shown["structuredContent"]["screen_point"], json!([3, 4]));
        assert_eq!(shown["structuredContent"]["warning"], "the pointer stayed");
    }

    #[test]
    fn a_failure_shows_only_its_outer_message() {
        // A cause can name paths the caller did not.
        let error = anyhow::anyhow!("inner").context("Capture error: outer");
        assert_eq!(
            wire(error),
            json!({
                "content": [{"type": "text", "text": "Capture error: outer"}],
                "isError": true,
            })
        );
    }
}

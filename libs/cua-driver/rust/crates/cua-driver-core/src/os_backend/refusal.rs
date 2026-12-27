// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Why native code did not do what a call asked. Native code names the reason
//! and the evidence. Core turns it into a tool result, so each reason has one
//! envelope.

use super::{
    ActivateFault, FocusGuardReport, FrameFault, KillFault, LaunchFault, ShotFault, WindowFault,
};
use crate::{
    action_record::ActionExecutionRecord,
    observations::ObservationRefusal,
    protocol::{Content, ToolResult},
};
use serde_json::{json, Value};
use std::borrow::Cow;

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
    /// The display is off and would not wake, so there is nothing to capture.
    #[error("{0}")]
    DisplayAsleep(String),
    /// Something the caller can read about in `fields`, an object published
    /// beside the message, is in the way.
    #[error("{detail}")]
    Blocked {
        detail: Cow<'static, str>,
        fields: Value,
        /// Text published after `detail`.
        notes: Vec<Content>,
        /// What the recording keeps of input that went out all the same.
        record: Option<Box<ActionExecutionRecord>>,
    },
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

    /// A reason with a `code`, its message and an object of evidence
    /// published beside them.
    pub fn other(
        code: impl Into<Cow<'static, str>>,
        detail: impl Into<Cow<'static, str>>,
        mut fields: Value,
    ) -> Self {
        fields["code"] = json!(code.into());
        Self::reported(detail, fields)
    }

    /// Like [`Self::other`], for evidence that already has its `code` or none.
    pub fn reported(detail: impl Into<Cow<'static, str>>, fields: Value) -> Self {
        Self::Blocked {
            detail: detail.into(),
            fields,
            notes: Vec::new(),
            record: None,
        }
    }

    /// Background input can't reach the target and foreground input can:
    /// `why` it can is the reason of the escalation offered. `effect` is
    /// `refused` unless `fields` names the effect of input already sent.
    pub fn background(
        code: &'static str,
        detail: impl Into<Cow<'static, str>>,
        why: impl Into<String>,
        mut fields: Value,
    ) -> Self {
        if fields["effect"].is_null() {
            fields["effect"] = json!("refused");
        }
        fields["suggestion"] = json!("Retry this action with delivery_mode:\"foreground\".");
        fields["escalation"] = json!({"recommended": "foreground", "reason": why.into()});
        Self::other(code, detail, fields)
    }

    /// Set one published field, or replace it: a background route that works
    /// is a better `suggestion` than the foreground.
    pub fn with(mut self, field: &str, value: impl Into<Value>) -> Self {
        if let Self::Blocked { fields, .. } = &mut self {
            fields[field] = value.into();
        }
        self
    }

    /// Replace the message with `words` of it.
    pub fn reworded(mut self, words: impl FnOnce(&str) -> String) -> Self {
        if let Self::Blocked { detail, .. } = &mut self {
            *detail = words(detail).into();
        }
        self
    }

    /// Say `text` after the message.
    pub fn note(mut self, text: impl Into<String>) -> Self {
        if let Self::Blocked { notes, .. } = &mut self {
            notes.push(Content::text(text));
        }
        self
    }

    /// Some of the input went out first: `record` is what the recording keeps
    /// of it.
    pub fn after(mut self, sent: ActionExecutionRecord) -> Self {
        if let Self::Blocked { record, .. } = &mut self {
            *record = Some(Box::new(sent));
        }
        self
    }

    /// The evidence published beside the message, null without any.
    pub fn fields(&self) -> &Value {
        match self {
            Self::Blocked { fields, .. } => fields,
            _ => &Value::Null,
        }
    }

    pub fn code(&self) -> Option<&str> {
        self.fields()["code"].as_str()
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
            Refusal::DisplayAsleep(message) => {
                let refusal = json!({"code": "display_asleep", "message": message});
                let fields =
                    json!({"code": "display_asleep", "status": "refused", "refusal": refusal});
                ToolResult::error(message).with_structured(fields)
            }
            Refusal::Blocked {
                detail,
                fields,
                notes,
                record,
            } => {
                let mut result = ToolResult::error(detail).with_structured(fields);
                result.content.extend(notes);
                result.action_record = record.map(|record| *record);
                result
            }
            Refusal::Failed(error) => ToolResult::error(error.to_string()),
        }
    }
}

/// An error core already wrote, such as a missing argument.
impl From<ToolResult> for Refusal {
    fn from(result: ToolResult) -> Self {
        let mut content = result.content.into_iter();
        let detail = match content.next() {
            Some(Content::Text { text, .. }) => text,
            _ => String::new(),
        };
        match result.structured_content {
            Some(fields) => Self::Blocked {
                detail: detail.into(),
                fields,
                notes: content.collect(),
                record: result.action_record.map(Box::new),
            },
            None => Self::failed(detail),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        element_token::ResolvedElement, observations::Observations, security_prompt,
        snapshot_test_support::Payload,
    };

    fn wire(refusal: impl Into<Refusal>) -> Value {
        serde_json::to_value(ToolResult::from(refusal.into())).unwrap()
    }

    #[test]
    fn a_background_refusal_offers_the_foreground_retry() {
        let forged = json!({"event_kind": "mouse_click", "code": "forged", "suggestion": "forged"});
        let refusal = |fields| {
            Refusal::background(
                "background_occluded",
                "Not sent.",
                "a window covers it",
                fields,
            )
        };
        let mut expected = json!({
            "content": [{"type": "text", "text": "Not sent."}],
            "isError": true,
            "structuredContent": {
                "code": "background_occluded",
                "effect": "refused",
                "event_kind": "mouse_click",
                "suggestion": "Retry this action with delivery_mode:\"foreground\".",
                "escalation": {"recommended": "foreground", "reason": "a window covers it"},
            },
        });
        assert_eq!(wire(refusal(forged.clone())), expected);
        expected["structuredContent"]["suggestion"] = json!("use get_window_state");
        assert_eq!(
            wire(refusal(forged).with("suggestion", "use get_window_state")),
            expected
        );
        // Input that went out before the refusal keeps its own effect.
        let sent = wire(refusal(json!({"effect": "partial"})));
        assert_eq!(sent["structuredContent"]["effect"], "partial");
    }

    #[test]
    fn a_background_refusal_is_recorded_as_a_refusal() {
        let refusal = Refusal::background("background_unavailable", "No.", "dropped", json!({}));
        let record = crate::action_record::ActionExecutionRecord::from_legacy(
            "press_key",
            &json!({"pid": 1, "window_id": 2, "key": "f5", "delivery_mode": "background"}),
            &wire(refusal)["structuredContent"],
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
    fn a_reason_publishes_its_code_and_evidence() {
        assert_eq!(
            wire(Refusal::other(
                "window_id_not_found",
                "gone",
                json!({"pid": 42, "code": "forged"})
            )),
            json!({
                "content": [{"type": "text", "text": "gone"}],
                "isError": true,
                "structuredContent": {"code": "window_id_not_found", "pid": 42},
            })
        );
    }

    #[test]
    fn an_error_core_wrote_crosses_the_boundary_unchanged() {
        let written = [
            ToolResult::error("Missing required integer field: pid"),
            ToolResult::from(security_prompt::refusal("SecurityAgent")),
        ];
        for result in written {
            let expected = serde_json::to_value(&result).unwrap();
            assert_eq!(wire(result), expected);
        }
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

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a call is aimed at and what became of it. Native code answers with
//! these; core writes the tool result.

use super::Refusal;
use crate::{
    action_record::{
        ActionEffect, ActionEscalation, ActionEvidence, ActionExecutionRecord, ActionTransport,
        ActualDelivery, EscalationKind, EvidenceKind, RequestedDelivery,
    },
    protocol::{Content, ToolResult},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Pid(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WindowId(pub u64);

/// One window of one process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WindowTarget {
    pub pid: Pid,
    pub window: WindowId,
}

impl WindowTarget {
    pub const fn new(pid: u32, window: u64) -> Self {
        Self {
            pid: Pid(pid),
            window: WindowId(window),
        }
    }

    /// The key [`crate::observations::Observations`] files a window under.
    pub(crate) fn key(self) -> (i32, u64) {
        (self.pid.0 as i32, self.window.0)
    }
}

/// Input native code sent. Input it did not send is a [`Refusal`].
#[derive(Clone, Debug)]
pub struct DeliveryOutcome {
    /// The native route, the mode it used, and what the target showed of the
    /// effect. Core fills in the mode the caller requested.
    pub record: ActionExecutionRecord,
    /// What went where, for the caller to read.
    pub summary: String,
    /// Notes and images published after the summary.
    pub more: Vec<Content>,
}

impl DeliveryOutcome {
    /// Sent by `transport`; nothing yet says whether it had an effect.
    pub fn sent(
        transport: ActionTransport,
        mode: impl Into<ActualDelivery>,
        summary: impl Into<String>,
    ) -> Self {
        let mut record = ActionExecutionRecord::new(
            ActionEffect::Unverifiable,
            transport,
            RequestedDelivery::Background,
        );
        record.actual_delivery = Some(mode.into());
        Self {
            record,
            summary: summary.into(),
            more: Vec::new(),
        }
    }

    /// Sent to whatever has the pointer or the keyboard, not to one window.
    pub fn untargeted(transport: ActionTransport, summary: impl Into<String>) -> Self {
        Self::sent(transport, ActualDelivery::NotApplicable, summary)
    }

    /// The target shows the effect.
    pub fn verified(self, kind: EvidenceKind, detail: impl Into<String>) -> Self {
        self.effect(ActionEffect::Confirmed).evidence(kind, detail)
    }

    pub fn effect(mut self, effect: ActionEffect) -> Self {
        self.record.effect = effect;
        self
    }

    /// Add what was observed. The first observation of a kind is the one kept.
    pub fn evidence(mut self, kind: EvidenceKind, detail: impl Into<String>) -> Self {
        let evidence = &mut self.record.evidence;
        if evidence.iter().all(|known| known.kind != kind) {
            let detail = detail.into();
            evidence.push(ActionEvidence { kind, detail });
        }
        self
    }

    /// How many of the action's parts the target acknowledged.
    pub fn counted(mut self, delivered: u32) -> Self {
        self.record.delivered_count = Some(delivered);
        self
    }

    /// What the recording keeps beside the summary.
    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.record.detail = Some(detail.into());
        self
    }

    pub fn note(mut self, text: impl Into<String>) -> Self {
        self.more.push(Content::text(text));
        self
    }

    pub fn image(mut self, png: &[u8]) -> Self {
        self.more.push(Content::image_png(STANDARD.encode(png)));
        self
    }

    /// Another way to try when this one had no effect.
    pub fn escalate(mut self, kind: EscalationKind, reason: impl Into<String>) -> Self {
        self.record.escalation = Some(ActionEscalation {
            kind,
            detail: Some(reason.into()),
        });
        self
    }

    /// Input that went out and may or may not have taken effect: an error that
    /// says so, so that nobody sends it a second time.
    pub fn lost(self) -> Refusal {
        let public = self.record.public_result();
        let public = public.expect("lost input was delivered and counted");
        Refusal::Blocked {
            fields: serde_json::to_value(public).expect("an action result serializes"),
            detail: self.summary.into(),
            notes: Vec::new(),
            record: Some(Box::new(self.record)),
        }
    }
}

impl From<DeliveryOutcome> for ToolResult {
    fn from(outcome: DeliveryOutcome) -> Self {
        let mut record = outcome.record;
        // Only what the contract publishes as evidence confirms an effect.
        if record.validate().is_err() && record.effect == ActionEffect::Confirmed {
            record.effect = ActionEffect::Unverifiable;
        }
        let mut result = ToolResult::text(outcome.summary);
        result.content.extend(outcome.more);
        result.with_action_record(record)
    }
}

/// The result of a call that asked for `requested` delivery.
pub(super) fn delivered(
    outcome: impl Into<ToolResult>,
    requested: RequestedDelivery,
) -> ToolResult {
    let mut result = outcome.into();
    if let Some(record) = &mut result.action_record {
        record.requested_delivery = requested;
    }
    result
}

/// What a call that sends no input did or found: a sentence, and an object of
/// facts for programs, null when the sentence says it all.
#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub summary: String,
    pub facts: Value,
    /// Text published after the summary.
    pub notes: Vec<String>,
}

impl Answer {
    pub fn new(summary: impl Into<String>, facts: Value) -> Self {
        Self {
            summary: summary.into(),
            facts,
            notes: Vec::new(),
        }
    }

    pub fn note(mut self, text: impl Into<String>) -> Self {
        self.notes.push(text.into());
        self
    }
}

impl From<Answer> for ToolResult {
    fn from(answer: Answer) -> Self {
        let Answer {
            summary,
            facts,
            notes,
        } = answer;
        let mut result = ToolResult::text(summary);
        result.content.extend(notes.into_iter().map(Content::text));
        if facts.is_null() {
            return result;
        }
        result.with_structured(facts)
    }
}

impl<T: Into<ToolResult>> From<Result<T, Refusal>> for ToolResult {
    fn from(result: Result<T, Refusal>) -> Self {
        result.map_or_else(Into::into, Into::into)
    }
}

/// The desktop a `scope:"desktop"` action aims at.
#[derive(Clone, Debug, PartialEq)]
pub struct Display {
    pub width: i64,
    pub height: i64,
    /// What a coordinate counts: `points`, or `pixels` where the two differ.
    pub unit: &'static str,
    pub scale: f64,
    /// The outputs it spans, where the session reports them.
    pub monitors: Option<Monitors>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Monitors {
    /// The desktop frame's top-left corner in window coordinates. An output
    /// can lie left of or above (0, 0).
    pub origin: (i32, i32),
    /// One record per connected output, powered or not.
    pub outputs: Value,
}

impl From<Display> for ToolResult {
    fn from(display: Display) -> Self {
        let Display {
            width: w,
            height: h,
            unit,
            scale,
            monitors,
        } = display;
        let mut facts = json!({"width": w, "height": h, "scale_factor": scale});
        let Some(Monitors { origin, outputs }) = monitors else {
            return Answer::new(format!("✅ Main display: {w}x{h} {unit} @ {scale}x"), facts)
                .into();
        };
        // Which monitors are on: the desktop frame covers those only, and
        // changes as they turn on or off.
        let mut text = format!(
            "✅ Desktop frame: {w}x{h} {unit} @ {scale}x, spanning every monitor that is on.\n"
        );
        let lines: Vec<_> = outputs
            .as_array()
            .into_iter()
            .flatten()
            .map(|output| {
                let name = output["name"].as_str().unwrap_or("?");
                match (&output["frame_x"], &output["frame_y"]) {
                    (Value::Number(x), Value::Number(y)) if output["powered"] == true => format!(
                        "{name} {}x{} on, at ({x},{y}) in the desktop frame",
                        output["width"], output["height"]
                    ),
                    _ => format!("{name} off (standby), not in the desktop frame"),
                }
            })
            .collect();
        text.push_str(&lines.join("\n"));
        facts["frame_origin"] = json!({"x": origin.0, "y": origin.1});
        facts["monitors"] = outputs;
        Answer::new(text, facts).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn public(outcome: DeliveryOutcome) -> Value {
        let result = ToolResult::from(outcome);
        serde_json::to_value(result.action_record.unwrap().public_result().unwrap()).unwrap()
    }

    #[test]
    fn an_outcome_publishes_its_route_mode_count_and_escalation() {
        let sent = DeliveryOutcome::sent(
            ActionTransport::WindowsPostMessage,
            ActualDelivery::Background,
            "Sent.",
        )
        .counted(3)
        .escalate(EscalationKind::RetryWithForegroundDelivery, "unread");
        let expected = json!({
            "effect": "unverifiable",
            "route": "synthetic_events",
            "delivery": {"mode": "background", "delivered_count": 3},
            "escalation": {"target": "foreground", "reason": "delivery_failed"},
        });
        assert_eq!(public(sent), expected);
        let untargeted = DeliveryOutcome::untargeted(ActionTransport::WindowsSendInput, "Sent.");
        assert_eq!(public(untargeted)["delivery"]["mode"], "not_applicable");
    }

    #[test]
    fn only_published_evidence_confirms_an_effect() {
        let sent = |kind| {
            let transport = ActionTransport::MacosAxValue;
            DeliveryOutcome::sent(transport, ActualDelivery::Background, "Wrote.")
                .verified(kind, "the target shows it")
        };
        let read_back = public(sent(EvidenceKind::AccessibilityReadback));
        assert_eq!(read_back["effect"], "confirmed");
        let accepted = public(sent(EvidenceKind::NativeApiResult));
        assert_eq!(accepted["effect"], "unverifiable");
    }

    #[test]
    fn lost_input_is_an_error_that_keeps_its_count_and_record() {
        let lost = DeliveryOutcome::sent(
            ActionTransport::LinuxHyprlandIsolatedInput,
            ActualDelivery::Background,
            "2 of 5 went out.",
        )
        .effect(ActionEffect::Partial)
        .counted(2)
        .lost();
        let result = ToolResult::from(lost);
        assert_eq!(result.is_error, Some(true));
        let fields = result.structured_content.unwrap();
        assert_eq!(fields["effect"], "partial");
        assert_eq!(fields["delivery"]["delivered_count"], 2);
        assert_eq!(result.action_record.unwrap().delivered_count, Some(2));
    }

    #[test]
    fn an_answer_publishes_facts_only_when_it_has_some() {
        let wire = |answer: Answer| serde_json::to_value(ToolResult::from(answer)).unwrap();
        let said = wire(Answer::new("Done.", Value::Null).note("Also."));
        assert_eq!(
            said,
            json!({"content": [{"type": "text", "text": "Done."}, {"type": "text", "text": "Also."}]})
        );
        let facts = wire(Answer::new("Done.", json!({"pid": 7})));
        assert_eq!(facts["structuredContent"], json!({"pid": 7}));
    }

    #[test]
    fn a_display_names_its_unit() {
        let display = Display {
            width: 1920,
            height: 1080,
            unit: "pixels",
            scale: 1.5,
            monitors: None,
        };
        let wire = serde_json::to_value(ToolResult::from(display)).unwrap();
        assert_eq!(
            wire["content"][0]["text"],
            "✅ Main display: 1920x1080 pixels @ 1.5x"
        );
        assert_eq!(
            wire["structuredContent"],
            json!({"width": 1920, "height": 1080, "scale_factor": 1.5})
        );
    }
}

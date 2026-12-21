// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Action records for the browser input tools.
//!
//! `browser_click`, `browser_pointer` and `browser_type` build their
//! [`ActionExecutionRecord`] here from what the tool did, including every
//! refusal. The dispatch seam publishes that record as the public
//! `ActionResult`; it does not read the tools' structured JSON back.

use serde_json::Value;

use crate::action_record::{
    ActionEffect, ActionEscalation, ActionEvidence, ActionExecutionRecord,
    ActionExecutionRecordBuilder, ActionTransport, ActualDelivery, EscalationKind, EvidenceKind,
    RequestedDelivery,
};
use crate::protocol::ToolResult;

use super::refusal::BrowserRefusal;

/// Why a click that opened a page-owned dialog asks for a page action.
const DIALOG_OPENED: &str = "the click opened a page-owned JavaScript dialog; resolve it with browser_dialog, then refresh page state";

/// One browser input call: the CDP transport it uses and the delivery mode
/// the caller asked for. Both come from the request, so a refusal carries
/// them as well as a delivered action does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BrowserAction {
    transport: ActionTransport,
    requested: RequestedDelivery,
}

impl BrowserAction {
    /// `browser_click` or `browser_pointer`: trusted CDP mouse input, or the
    /// page function an explicit `input_route="dom_event"` runs.
    pub(crate) fn pointer(args: &Value) -> Self {
        let transport = if args.get("input_route").and_then(Value::as_str) == Some("dom_event") {
            ActionTransport::BrowserCdpRuntimeFunction
        } else {
            ActionTransport::BrowserCdpInputMouse
        };
        Self {
            transport,
            requested: requested_delivery(args),
        }
    }

    /// `browser_type`: CDP text and key input.
    pub(crate) fn keys(args: &Value) -> Self {
        Self {
            transport: ActionTransport::BrowserCdpInputKey,
            requested: requested_delivery(args),
        }
    }

    /// A record of this call with the given effect.
    pub(crate) fn record(self, effect: ActionEffect) -> ActionExecutionRecordBuilder {
        ActionExecutionRecord::builder(effect, self.transport, self.requested)
    }

    /// Delivered, with no readback of what the page did with it.
    pub(crate) fn unverifiable(self, delivery: ActualDelivery) -> ActionExecutionRecordBuilder {
        self.record(ActionEffect::Unverifiable)
            .actual_delivery(delivery)
    }

    /// Delivered, and the page then opened a dialog that blocks any readback.
    pub(crate) fn opened_dialog(self, delivery: ActualDelivery) -> ActionExecutionRecord {
        self.unverifiable(delivery)
            .escalation(ActionEscalation {
                kind: EscalationKind::RetryWithPageAction,
                detail: Some(DIALOG_OPENED.to_owned()),
            })
            .build()
            .expect("a dialog-blocked browser action record satisfies the stable contract")
    }

    /// Typing that delivered every character. `text_present` is the field's
    /// readback: confirmed when it now holds the text, a suspected no-op when
    /// it does not, unverifiable when there was no readback.
    pub(crate) fn typed(self, text_present: Option<bool>, delivered: u32) -> ActionExecutionRecord {
        let Some(present) = text_present else {
            return self
                .unverifiable(ActualDelivery::Background)
                .delivered_count(delivered)
                .build()
                .expect("a typing record satisfies the stable contract");
        };
        let (effect, detail) = if present {
            (ActionEffect::Confirmed, "the field contains the typed text")
        } else {
            (
                ActionEffect::SuspectedNoop,
                "the field does not contain the typed text",
            )
        };
        self.record(effect)
            .actual_delivery(ActualDelivery::Background)
            .delivered_count(delivered)
            .evidence(ActionEvidence {
                kind: EvidenceKind::BrowserReadback,
                detail: detail.to_owned(),
            })
            .build()
            .expect("a typing record satisfies the stable contract")
    }

    /// Only the first `delivered` characters of a typing request landed.
    pub(crate) fn partial(self, delivered: u32) -> ActionExecutionRecord {
        self.record(ActionEffect::Partial)
            .actual_delivery(ActualDelivery::Background)
            .delivered_count(delivered)
            .build()
            .expect("a partial browser action record satisfies the stable contract")
    }

    /// Refused before anything was delivered.
    pub(crate) fn refused(self, refusal: &BrowserRefusal) -> ActionExecutionRecord {
        let mut builder = self
            .record(ActionEffect::Refused)
            .refusal(refusal.code.as_str(), Some(refusal.message.clone()));
        if let Some(kind) = refusal.code.escalation() {
            builder = builder.escalation(ActionEscalation { kind, detail: None });
        }
        builder
            .build()
            .expect("a browser refusal record satisfies the stable contract")
    }

    /// The tool result for a finished call. A refusal keeps its diagnostic
    /// text and structured refusal, and gains its record here.
    pub(crate) fn finish(self, outcome: Result<ToolResult, BrowserRefusal>) -> ToolResult {
        match outcome {
            Ok(result) => result,
            Err(refusal) => refusal
                .to_tool_result()
                .with_action_record(self.refused(&refusal)),
        }
    }
}

/// The delivery mode the request names. Browser input is page-scoped, so a
/// request that names none has no window delivery mode to ask for.
fn requested_delivery(args: &Value) -> RequestedDelivery {
    match args.get("delivery_mode").and_then(Value::as_str) {
        Some("foreground") => RequestedDelivery::Foreground,
        Some("background") => RequestedDelivery::Background,
        _ => RequestedDelivery::NotApplicable,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::browser::refusal::BrowserRefusalCode;

    fn refusal(code: BrowserRefusalCode) -> BrowserRefusal {
        BrowserRefusal::new(code, "why")
    }

    fn refused(route: &str, code: &str, escalation: Option<(&str, &str)>) -> Value {
        let mut value = json!({
            "effect": "refused",
            "route": route,
            "error": {"code": code, "hint": "why"},
        });
        if let Some((target, reason)) = escalation {
            value["escalation"] = json!({"target": target, "reason": reason});
        }
        value
    }

    /// Each browser outcome keeps the public projection `from_legacy` gave
    /// its legacy payload before the producers built their own records.
    #[test]
    fn browser_action_outcomes_keep_their_public_projection() {
        let trusted = BrowserAction::pointer(&json!({}));
        let foreground = BrowserAction::pointer(&json!({"delivery_mode": "foreground"}));
        let dom = BrowserAction::pointer(&json!({"input_route": "dom_event"}));
        let keys = BrowserAction::keys(&json!({}));
        let delivered = |action: BrowserAction, delivery| action.unverifiable(delivery).build();
        let cases = [
            // A coordinate click, or any pointer gesture, on either route.
            (
                delivered(trusted, ActualDelivery::Background),
                json!({"effect": "unverifiable", "route": "trusted_input", "delivery": {"mode": "background"}}),
            ),
            (
                delivered(foreground, ActualDelivery::Foreground),
                json!({"effect": "unverifiable", "route": "trusted_input", "delivery": {"mode": "foreground"}}),
            ),
            (
                delivered(dom, ActualDelivery::Background),
                json!({"effect": "unverifiable", "route": "dom", "delivery": {"mode": "background"}}),
            ),
            // A click whose handler opened a page-owned dialog.
            (
                Ok(dom.opened_dialog(ActualDelivery::Background)),
                json!({
                    "effect": "unverifiable",
                    "route": "dom",
                    "delivery": {"mode": "background"},
                    "escalation": {"target": "page", "reason": "effect_unconfirmed"},
                }),
            ),
            (
                Ok(foreground.opened_dialog(ActualDelivery::Foreground)),
                json!({
                    "effect": "unverifiable",
                    "route": "trusted_input",
                    "delivery": {"mode": "foreground"},
                    "escalation": {"target": "page", "reason": "effect_unconfirmed"},
                }),
            ),
            // Typing: every character, a proven prefix, or nothing.
            (
                keys.unverifiable(ActualDelivery::Background)
                    .delivered_count(3)
                    .build(),
                json!({"effect": "unverifiable", "route": "trusted_input", "delivery": {"mode": "background", "delivered_count": 3}}),
            ),
            (
                Ok(keys.partial(2)),
                json!({"effect": "partial", "route": "trusted_input", "delivery": {"mode": "background", "delivered_count": 2}}),
            ),
            (
                Ok(keys.refused(&refusal(BrowserRefusalCode::BrowserInputIncomplete))),
                refused("trusted_input", "browser_input_incomplete", None),
            ),
            // Refusals: the route the request named, and the next step its
            // code asks for.
            (
                Ok(dom.refused(&refusal(BrowserRefusalCode::BrowserRefStale))),
                refused(
                    "dom",
                    "browser_ref_stale",
                    Some(("page", "route_unavailable")),
                ),
            ),
            (
                Ok(foreground.refused(&refusal(BrowserRefusalCode::BrowserWrongTargetRefused))),
                refused(
                    "trusted_input",
                    "browser_wrong_target_refused",
                    Some(("page", "route_unavailable")),
                ),
            ),
            (
                Ok(keys.refused(&refusal(BrowserRefusalCode::BrowserConsentRequired))),
                refused(
                    "trusted_input",
                    "browser_consent_required",
                    Some(("session", "permission_required")),
                ),
            ),
            (
                Ok(trusted.refused(&refusal(BrowserRefusalCode::BrowserRequiresSetup))),
                refused(
                    "trusted_input",
                    "browser_requires_setup",
                    Some(("session", "route_unavailable")),
                ),
            ),
            (
                Ok(trusted.refused(&refusal(BrowserRefusalCode::BackgroundUnavailable))),
                refused("trusted_input", "background_unavailable", None),
            ),
        ];
        for (record, expected) in cases {
            let record = record.expect("browser action record satisfies the stable contract");
            assert_eq!(
                serde_json::to_value(record.public_result().unwrap()).unwrap(),
                expected,
                "{record:?}"
            );
        }
    }

    /// A refusal keeps its diagnostic text and structured refusal, and
    /// carries the record the dispatch seam publishes.
    #[test]
    fn a_refused_call_keeps_its_diagnostics_and_gains_its_record() {
        let action = BrowserAction::keys(&json!({"delivery_mode": "background"}));
        let result = action.finish(Err(refusal(BrowserRefusalCode::BrowserRefStale)));
        assert_eq!(
            result.structured_content.as_ref().unwrap()["refusal"]["code"],
            "browser_ref_stale"
        );
        let record = result.action_record.expect("refusal record");
        assert_eq!(record.effect, ActionEffect::Refused);
        assert_eq!(record.transport, ActionTransport::BrowserCdpInputKey);
        assert_eq!(record.requested_delivery, RequestedDelivery::Background);
        assert_eq!(record.actual_delivery, None);
    }

    #[test]
    fn requested_delivery_follows_the_request() {
        for (args, requested) in [
            (json!({}), RequestedDelivery::NotApplicable),
            (
                json!({"delivery_mode": "background"}),
                RequestedDelivery::Background,
            ),
            (
                json!({"delivery_mode": "foreground"}),
                RequestedDelivery::Foreground,
            ),
        ] {
            assert_eq!(BrowserAction::pointer(&args).requested, requested, "{args}");
        }
    }
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::{
    action_record::EscalationKind,
    os::*,
    protocol::{Content, ToolResult},
};
use serde_json::{json, Value};
use std::fmt;
impl Refusal {
    pub(crate) fn fields(&self) -> Value {
        match self {
            Self::Stale(refusal) => json!({"code": refusal.code()}),
            Self::Fault(fault) => fault.fields(&fault.to_string()),
        }
    }
}
fn way(kind: EscalationKind) -> (&'static str, &'static str) {
    match kind {
        EscalationKind::RetryWithForegroundDelivery => (
            "foreground",
            "Retry with delivery_mode:\"foreground\" if nobody is using this screen or the user \
             agrees.",
        ),
        EscalationKind::RetryWithPixelTarget => ("px", "Act by pixel (x,y) from a new screenshot."),
        EscalationKind::RetryWithPageAction => (
            "page",
            "Use the browser tools, starting with get_browser_state.",
        ),
        EscalationKind::PrepareSession => ("session", "Prepare the session first."),
    }
}

impl Fault {
    /// The way on, if there is one.
    fn hint(&self) -> Option<&'static str> {
        let way = self.escalation.map(|kind| way(kind).1);
        way.or_else(|| self.code.hint())
    }

    fn fields(&self, text: &str) -> Value {
        let mut fields = json!({
            "code": self.code,
            "effect": self.effect.as_str(),
            "status": if self.effect == Effect::Refused { "refused" } else { "failed" },
            "refusal": {"code": self.code, "message": text},
        });
        let mut publish = |name: &str, value: Value| {
            if !value.is_null() {
                fields[name] = value;
            }
        };
        publish("reason", json!(self.reason));
        publish("pid", json!(self.target.0));
        publish("window_id", json!(self.target.1));
        publish("hint", json!(self.hint()));
        publish("warning", json!(self.caution));
        if let Some(kind) = self.escalation {
            let next = json!({"recommended": way(kind).0, "reason": self.detail});
            publish("escalation", next);
        }
        if let Some(at) = self.at {
            publish("window_point", json!(at.window));
            publish("screen_point", json!(at.screen));
        }
        fields
    }
}

/// The one sentence: the code, the cause, the point, what was sent, the way on.
impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let detail = self.detail.trim_end_matches('.');
        if self.code == RefusalCode::OperationFailed {
            write!(f, "{detail}.")?;
        } else {
            write!(f, "{}: {detail}.", self.code.as_str())?;
        }
        if let Some(PixelPoint { window, screen }) = self.at {
            write!(f, " [window_point={window:?}")?;
            if let Some(screen) = screen {
                write!(f, " screen_point={screen:?}")?;
            }
            f.write_str("]")?;
        }
        match self.effect {
            Effect::Refused => f.write_str(" Nothing was done.")?,
            Effect::Failed => {}
            Effect::Uncertain => f.write_str(
                " It may have taken effect: read the target again before you repeat it.",
            )?,
        }
        match self.hint() {
            Some(hint) => write!(f, " {hint}"),
            None => Ok(()),
        }
    }
}

impl From<Refusal> for ToolResult {
    fn from(refusal: Refusal) -> Self {
        let fault = match refusal {
            Refusal::Stale(refusal) => return (*refusal).into(),
            Refusal::Fault(fault) => *fault,
        };
        let text = fault.to_string();
        let mut result = Self::error(text.clone()).with_structured(fault.fields(&text));
        let beside = fault.caution.map(|caution| format!("Warning: {caution}."));
        result.content.extend(beside.map(Content::text));
        result.action_record = fault.sent.map(|sent| *sent);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        action_record::ActionExecutionRecord, background_input::BackgroundRefusal,
        element_token::ResolvedElement, observations::Observations, snapshot_test_support::Payload,
    };

    fn wire(refusal: impl Into<Refusal>) -> Value {
        serde_json::to_value(ToolResult::from(refusal.into())).unwrap()
    }

    #[test]
    fn a_background_refusal_is_recorded_as_a_refusal() {
        let refusal = Refusal::background("the control reads the live keyboard");
        assert_eq!(refusal.code(), "background_unavailable");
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
        let code = public.error.map(|error| error.code);
        assert_eq!(code.as_deref(), Some("background_unavailable"));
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
        let typed = Refusal::from(store.locate(42, &args).err().unwrap());
        assert_eq!(typed.code(), "stale_element_token");
        assert_eq!(typed.to_string(), expected["content"][0]["text"]);
        assert_eq!(wire(typed), expected);
    }

    #[test]
    fn one_sentence_names_the_cause_the_point_the_effect_and_the_way_on() {
        let refusal = Refusal::new(RefusalCode::StaleElementToken, "AXPress returned -25202")
            .reason("gone")
            .target(4, 9)
            .at(PixelPoint {
                window: (1, 2),
                screen: Some((3, 4)),
            })
            .beside("the pointer stayed");
        let shown = wire(refusal);
        assert_eq!(
            shown["content"][0]["text"],
            "stale_element_token: AXPress returned -25202. [window_point=(1, 2) \
             screen_point=(3, 4)] Nothing was done. Call get_window_state again and act on the \
             new snapshot."
        );
        assert_eq!(shown["content"][1]["text"], "Warning: the pointer stayed.");
        let facts = &shown["structuredContent"];
        assert_eq!((&facts["pid"], &facts["window_id"]), (&json!(4), &json!(9)));
        assert_eq!(
            (&facts["reason"], &facts["warning"]),
            (&json!("gone"), &json!("the pointer stayed"))
        );
        assert_eq!(facts["screen_point"], json!([3, 4]));
        assert_eq!(facts["refusal"]["code"], facts["code"]);
    }

    #[test]
    fn input_that_may_have_landed_is_never_called_refused() {
        let facts = Refusal::uncertain("the connection ended").fields();
        assert_eq!(
            (&facts["effect"], &facts["status"]),
            (&json!("unknown"), &json!("failed"))
        );
        assert!(Refusal::uncertain("x")
            .to_string()
            .contains("may have taken effect"));
    }

    #[test]
    fn an_error_shows_its_outer_message_or_the_refusal_it_carries() {
        let hidden = anyhow::anyhow!("inner").context("Capture error: outer");
        assert_eq!(Refusal::from(hidden).to_string(), "Capture error: outer.");
        let carried = anyhow::Error::new(Refusal::background("no route"));
        assert!(Refusal::from(carried).is(RefusalCode::BackgroundUnavailable));
        let locked = format!("{}: tty2", crate::screen_lock::SCREEN_LOCKED_CODE);
        assert!(Refusal::from(anyhow::Error::msg(locked)).is(RefusalCode::ScreenLocked));
    }

    #[test]
    fn the_exact_target_decision_keeps_its_own_code_as_the_reason() {
        let gate = |code| {
            Refusal::gate(&BackgroundRefusal {
                code,
                reason: "why".into(),
                advice: None,
            })
        };
        assert!(gate("window_not_found").is(RefusalCode::WindowNotFound));
        let key = gate("window_not_key");
        assert!(key.is(RefusalCode::BackgroundUnavailable));
        assert_eq!(key.fault().unwrap().reason, Some("window_not_key"));
    }

    #[test]
    fn a_code_reads_the_same_alone_and_in_json() {
        for code in [
            RefusalCode::InvalidArguments,
            RefusalCode::BackgroundUipiBlocked,
        ] {
            assert_eq!(json!(code), code.as_str());
        }
    }
}

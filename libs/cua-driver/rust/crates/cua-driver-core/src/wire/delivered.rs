// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The sentence about input that went out, the same on every OS: how sure the
//! effect is, what was done, to what, in which mode, and what to know next.

use crate::{
    action_record::{ActionEffect, ActualDelivery, EvidenceKind, RequestedDelivery},
    os::{DeliveryOutcome, Did, ElementName, Place},
    protocol::{Content, ToolResult},
};
use base64::{engine::general_purpose::STANDARD, Engine as _};

fn lead(effect: ActionEffect) -> &'static str {
    match effect {
        ActionEffect::Confirmed => "✅",
        ActionEffect::Unverifiable => "Sent, effect not verified:",
        ActionEffect::SuspectedNoop => "Sent, but probably had no effect:",
        ActionEffect::Partial => "Partly done:",
        ActionEffect::Refused => "Refused:",
    }
}

fn held(modifiers: &[String]) -> String {
    if modifiers.is_empty() {
        String::new()
    } else {
        format!(" with {} held", modifiers.join("+"))
    }
}

fn verb(did: &Did, action: Option<&str>) -> String {
    if let Some(action) = action {
        return match did {
            Did::Value(value) => format!("set the value to {value:?} with {action}"),
            Did::Text { chars } => format!("wrote {chars} character(s) with {action}"),
            _ => format!("performed {action}"),
        };
    }
    match did {
        Did::Click {
            button,
            count,
            modifiers,
        } => {
            let press = match (button.as_str(), count) {
                ("left", 1) => "clicked".to_owned(),
                ("left", 2) => "double-clicked".to_owned(),
                ("left", 3) => "triple-clicked".to_owned(),
                (button, 1) => format!("{button}-clicked"),
                (button, count) => format!("{button}-clicked {count} times"),
            };
            format!("{press}{}", held(modifiers))
        }
        Did::Button(crate::os::Hold::Down, name) => format!("held the {name} button down"),
        Did::Button(crate::os::Hold::Up, name) => format!("released the {name} button"),
        Did::Hover => "moved the pointer".into(),
        Did::Drag {
            to: (x, y),
            button,
            modifiers,
        } => {
            let button = if button == "left" {
                String::new()
            } else {
                format!(" with the {button} button")
            };
            format!("dragged to ({x:.0}, {y:.0}){button}{}", held(modifiers))
        }
        Did::Scroll {
            direction,
            by,
            amount,
        } => format!("scrolled {direction} by {amount} {by}(s)"),
        Did::Key(chord) => format!("pressed {chord}"),
        Did::Text { chars } => format!("typed {chars} character(s)"),
        Did::Value(value) => format!("entered {value:?}"),
        Did::Menu(path) => format!("chose {}", path.join(" > ")),
    }
}

fn place(place: &Place, element: Option<&ElementName>, screen: Option<(f64, f64)>) -> String {
    let mut words = String::new();
    if let Some(index) = place.element {
        words.push_str(&format!(" on element [{index}]"));
        if let Some(name) = element {
            words.push_str(&format!(" {} \"{}\"", name.role, name.label));
        }
    } else if let Some((x, y)) = place.point {
        words.push_str(&format!(" at ({x:.0}, {y:.0})"));
    }
    if let Some((x, y)) = screen.filter(|_| place.pid.is_some()) {
        words.push_str(&format!(" [screen ({x:.0}, {y:.0})]"));
    }
    match (place.window, place.pid) {
        (Some(window), Some(pid)) => words.push_str(&format!(" in window {window} of pid {pid}")),
        (None, Some(pid)) => words.push_str(&format!(" in pid {pid}")),
        (Some(window), None) => words.push_str(&format!(" in window {window}")),
        (None, None) => words.push_str(" on the desktop"),
    }
    words
}

fn mode(mode: Option<ActualDelivery>) -> &'static str {
    match mode {
        Some(ActualDelivery::Background) => ", in the background",
        Some(ActualDelivery::Foreground) => ", in the foreground",
        _ => "",
    }
}

/// What was asked, and what native code answered.
pub(crate) fn delivered(
    did: &Did,
    aimed: &Place,
    outcome: DeliveryOutcome,
    requested: RequestedDelivery,
) -> ToolResult {
    let DeliveryOutcome {
        mut record,
        action,
        element,
        screen,
        notes,
        image,
    } = outcome;
    record.requested_delivery = requested;
    record.effect = record.supported_effect();
    let mut text = format!(
        "{} {}{}{}.",
        lead(record.effect),
        verb(did, action.as_deref()),
        place(aimed, element.as_ref(), screen),
        mode(record.actual_delivery),
    );
    let seen = record.evidence.iter().filter(|evidence| {
        !matches!(evidence.kind, EvidenceKind::NativeApiResult) && !evidence.detail.is_empty()
    });
    for evidence in seen {
        text.push_str(&format!(
            " Seen: {}.",
            evidence.detail.trim_end_matches('.')
        ));
    }
    for beside in &notes {
        text.push(' ');
        text.push_str(beside);
    }
    let escalation = record.escalation.as_ref();
    if let Some(way) = escalation.and_then(|escalation| escalation.detail.as_ref()) {
        text.push_str(&format!(" If it had no effect: {way}."));
    }
    let mut result = ToolResult::text(text);
    result.content.extend(
        image
            .and_then(|frame| frame.into_png().ok())
            .map(|png| Content::image_png(STANDARD.encode(png))),
    );
    result.with_action_record(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        action_record::{ActionTransport, EscalationKind},
        os::{notes, Changes},
    };

    fn said(did: Did, aimed: Place, outcome: DeliveryOutcome) -> String {
        let result = delivered(&did, &aimed, outcome, RequestedDelivery::Background);
        match &result.content[0] {
            Content::Text { text, .. } => text.clone(),
            other => panic!("{other:?}"),
        }
    }

    fn click() -> Did {
        Did::Click {
            button: "left".into(),
            count: 2,
            modifiers: vec!["ctrl".into()],
        }
    }

    fn sent() -> DeliveryOutcome {
        DeliveryOutcome::sent(ActionTransport::MacosCgEventPid, ActualDelivery::Background)
    }

    const WINDOW: Place = Place {
        pid: Some(4),
        window: Some(9),
        element: None,
        point: Some((10.0, 20.4)),
    };

    #[test]
    fn a_sentence_says_what_was_done_and_how_sure_that_is() {
        assert_eq!(
            said(click(), WINDOW, sent().at(110.0, 220.0)),
            "Sent, effect not verified: double-clicked with ctrl held at (10, 20) \
             [screen (110, 220)] in window 9 of pid 4, in the background."
        );
        let named = Place {
            element: Some(2),
            ..WINDOW
        };
        let pressed = sent()
            .by("AXPress")
            .on("AXButton", "OK")
            .verified(EvidenceKind::AccessibilityReadback, "AXValue 0 -> 1")
            .note(notes::STILL_RUNNING);
        assert_eq!(
            said(click(), named, pressed),
            "✅ performed AXPress on element [2] AXButton \"OK\" in window 9 of pid 4, in the \
             background. Seen: AXValue 0 -> 1. The app had not returned yet; call \
             get_window_state to see the result."
        );
    }

    #[test]
    fn only_a_confirmed_effect_gets_the_check_mark() {
        for (effect, expected) in [
            (ActionEffect::Unverifiable, "Sent, effect not verified: "),
            (
                ActionEffect::SuspectedNoop,
                "Sent, but probably had no effect: ",
            ),
            (ActionEffect::Partial, "Partly done: "),
            // Nothing that the contract accepts as evidence came with it.
            (ActionEffect::Confirmed, "Sent, effect not verified: "),
        ] {
            let typed = said(Did::Text { chars: 3 }, WINDOW, sent().effect(effect));
            assert!(typed.starts_with(expected), "{effect:?}: {typed}");
        }
    }

    #[test]
    fn a_way_on_and_new_windows_follow_the_sentence() {
        let changes = Changes {
            opened: vec![
                ("Mail".into(), "Inbox".into()),
                ("Mail".into(), "New".into()),
            ],
            ..Changes::default()
        };
        let outcome = sent()
            .note(changes.to_string())
            .escalate(EscalationKind::RetryWithPixelTarget, "click its centre");
        let text = said(Did::Key("ctrl+n".into()), Place::default(), outcome);
        assert!(text.contains("pressed ctrl+n on the desktop"), "{text}");
        assert!(
            text.contains("opened new window(s): Mail (\"Inbox\", \"New\")."),
            "{text}"
        );
        assert!(
            text.ends_with("If it had no effect: click its centre."),
            "{text}"
        );
    }
}

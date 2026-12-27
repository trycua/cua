// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The sentence about input that went out, the same on every OS: how sure the
//! effect is, what was done, to what, in which mode, and what to know next.

use super::input_fault::caution;
use crate::{
    action_record::{ActionEffect, ActualDelivery, EvidenceKind, RequestedDelivery},
    os_backend::{Changes, DeliveryOutcome, Did, ElementName, Note, Place},
    protocol::{Content, ToolResult},
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use std::collections::BTreeMap;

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

/// `App ("Title", "Other"); App`
fn windows(opened: &[(String, String)]) -> String {
    let mut by_app: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (app, title) in opened {
        let titles = by_app.entry(app).or_default();
        if !title.is_empty() {
            titles.push(format!("\"{title}\""));
        }
    }
    let apps = by_app.into_iter().map(|(app, titles)| {
        if titles.is_empty() {
            app.to_owned()
        } else {
            format!("{app} ({})", titles.join(", "))
        }
    });
    apps.collect::<Vec<_>>().join("; ")
}

fn changes(changes: &Changes) -> String {
    let mut said = Vec::new();
    if !changes.earlier_opened.is_empty() {
        let opened = windows(&changes.earlier_opened);
        said.push(format!(
            "New window(s) since the previous action: {opened}."
        ));
    } else if changes.earlier_other_app {
        said.push("A different app came to the front after the previous action returned.".into());
    }
    if changes.deferred {
        said.push(
            "Window changes were not watched (post_action_wait \"none\"); a later one may be \
             reported with the next action on this process."
                .into(),
        );
    } else if !changes.opened.is_empty() {
        said.push(format!(
            "The action opened new window(s): {}.",
            windows(&changes.opened)
        ));
    } else if changes.other_app {
        said.push("The action brought a different app to the front.".into());
    }
    said.join(" ")
}

fn note(note: &Note) -> String {
    match note {
        Note::Caution(beside) => caution(beside),
        Note::Changes(seen) => changes(seen),
        Note::OpenedWindow(opened) => format!(
            "It opened window {} \"{}\"; call get_window_state with that window_id to act there.",
            opened.window, opened.title
        ),
        Note::ClosedWindow => "The window that held the focus closed.".into(),
        Note::MenuOpen { items } if items.is_empty() => {
            "Its menu is open; call get_window_state to read it.".into()
        }
        Note::MenuOpen { items } => format!("Its menu is open: {}.", items.join(", ")),
        Note::MenuKeepsFocus => "The target was left focused because a menu is open, and giving \
                                 the focus back would close it; call get_window_state to read it."
            .into(),
        Note::MenuNotSeen { waited } => format!(
            "No menu showed within {} ms; read the window before pressing again.",
            waited.as_millis()
        ),
        Note::StillRunning => {
            "The app had not returned yet; call get_window_state to see the result.".into()
        }
        Note::ScreenLocked => "The screen is locked: this went to the app's key window as it was \
                               before the lock."
            .into(),
        Note::ChromiumKeys => "Chromium and Electron drop background keys unless the page already \
                               has the focus. If nothing changed, act on an element_token or use \
                               the browser tools."
            .into(),
        Note::BrowserField => "This is the browser's own field, not one of the page.".into(),
        Note::WebEcho => "The page shows the text, but its scripts may not have been told; read \
                          the page before submitting."
            .into(),
        Note::ShownOnly => "Its shown text changed, which the app may not treat as a choice. If \
                            the app did not react, click it and then the option."
            .into(),
        Note::CaretUnknown => "The caret could not be read, so the text went in at the end. If \
                               that is wrong, use set_value to replace the whole value."
            .into(),
        Note::Terminal => {
            "A terminal shows what it was sent; read the screen for its answer.".into()
        }
        Note::Submitted => "Return was sent after the text.".into(),
        Note::ReturnWithheld { why } => format!("Return was not sent, because {why}."),
        Note::ShowsLater => "The page took the text but does not show it yet: read the field \
                             before typing it again."
            .into(),
        Note::NotCommitted { why } => format!("The app may not have taken the value: {why}."),
        Note::PutBack { raised, activated } => {
            let (what, undone) = match (raised, activated) {
                (true, true) => (
                    "came to the front",
                    "put the user's window back on top and made their app active again",
                ),
                (true, false) => (
                    "brought its window above the user's window",
                    "put the user's window back on top",
                ),
                (false, _) => (
                    "made itself the active app",
                    "made the user's app active again",
                ),
            };
            format!("The app {what} during this call; Cua Driver {undone}.")
        }
        Note::Retyped { chars } => {
            format!("The last {chars} character(s) had not shown and were typed again.")
        }
        Note::ReadsBack(value) => format!("It now reads {value:?}."),
        Note::CursorOnly => "Only the drawn cursor moved: the app saw no hover. To hover, repeat \
                             with delivery_mode:\"foreground\", which moves the real pointer, if \
                             nobody is using this screen or the user agrees."
            .into(),
        Note::HoverNeedsDesktop => "Only the drawn cursor moved: the app saw no hover. To hover, \
                                    repeat on the desktop with screen pixels, which moves the \
                                    real pointer, if nobody is using this screen or the user \
                                    agrees."
            .into(),
        Note::UseBrowserTools { pid, window } => {
            let window = window
                .map(|id| format!(" and window_id {id}"))
                .unwrap_or_default();
            format!(
                "This is a web browser page: use the browser tools, starting with \
                 get_browser_state for pid {pid}{window}."
            )
        }
        Note::NoTooltip { app } => format!(
            "{app} is not the active app, so it shows hover effects but no native tooltip. To \
             read one, call bring_to_front first if the user allows it."
        ),
        Note::Appeared(what) => format!("This appeared: {what}."),
        Note::TooltipNeedsDesktop => "The app saw the hover, but no tooltip appeared: GTK 3 shows \
                                      one only for the user's own pointer. To read it, repeat on \
                                      the desktop with screen pixels and dwell_ms, which moves \
                                      the real pointer, if the user agrees."
            .into(),
        Note::NothingChanged => "Nothing visible changed.".into(),
        Note::Ancestor { role } => format!("The {role} around it took the action."),
        Note::ScrollEnd => "The content is at its end in that direction.".into(),
        Note::Scrolled { from, to } => format!("The position went from {from:.2} to {to:.2}."),
        Note::FocusElsewhere { now } => format!("The focus is on {now} now."),
        Note::EnteredByKeys => "A direct write did not stay, so the value was typed.".into(),
        Note::Document { edited: true } => "The document has unsaved changes now.".into(),
        Note::Document { edited: false } => {
            "The document does not show as edited, so the app may not keep this change; type \
             into the field if it must be saved."
                .into()
        }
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
    // Only what the contract publishes as evidence confirms an effect.
    if record.validate().is_err() && record.effect == ActionEffect::Confirmed {
        record.effect = ActionEffect::Unverifiable;
    }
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
        text.push_str(&note(beside));
    }
    let escalation = record.escalation.as_ref();
    if let Some(way) = escalation.and_then(|escalation| escalation.detail.as_ref()) {
        text.push_str(&format!(" If it had no effect: {way}."));
    }
    let mut result = ToolResult::text(text);
    result
        .content
        .extend(image.map(|png| Content::image_png(STANDARD.encode(png))));
    result.with_action_record(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action_record::{ActionTransport, EscalationKind};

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
            .note(Note::StillRunning);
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
            .note(Note::Changes(changes))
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

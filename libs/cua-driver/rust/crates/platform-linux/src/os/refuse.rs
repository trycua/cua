// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a native step that failed, or that may have landed, means for the
//! caller.

use super::reach::ACTION_RETURN_WAIT;
use crate::{
    input::{
        delivery::{no_background_route, DeliveryMode},
        focus_report::FocusGuardReport,
        foreground::{self, CODE_TIMEOUT},
        Request,
    },
    wayland::agent_seat,
};
use anyhow::{Error, Result};
use cua_driver_core::{
    action_record::{ActionEffect, ActionTransport, ActualDelivery, EscalationKind},
    os::{notes, DeliveryOutcome, Effect, PixelPoint, Refusal, RefusalCode},
};
use std::time::Duration;

/// Why input failed. Everything without a reason of its own keeps its full
/// error chain in the text.
pub(crate) fn input_refusal(error: Error) -> Refusal {
    if error.is::<Refusal>() {
        return error.into();
    }
    if crate::input::is_uinput_unavailable(&error) {
        // The focus-free real-input route exists but this process cannot open
        // /dev/uinput, which the operator can change.
        let detail = format!("{error}; it needs write access to /dev/uinput");
        let foreground = agent_seat::foreground_input_available();
        return no_background_route("uinput_unavailable", detail, foreground);
    }
    let text = error.to_string();
    if let Some(refusal) = cua_driver_core::screen_lock::refusal_from_message(&text) {
        return refusal;
    }
    if foreground::error_code(&error).is_some() {
        return foreground_refusal(&text);
    }
    if let Some(over) = error.downcast_ref::<crate::input::TargetOccluded>() {
        return Refusal::new(RefusalCode::TargetOccluded, text)
            .escalate(EscalationKind::RetryWithForegroundDelivery)
            .target(None, over.target_window);
    }
    if let Some(outside) = error.downcast_ref::<crate::input::PointOutsideWindow>() {
        return Refusal::new(RefusalCode::InvalidArguments, text)
            .reason("point_outside_window")
            .target(None, outside.target_window);
    }
    if error.is::<crate::wayland::layout::PointOutsideDesktop>() {
        return Refusal::new(RefusalCode::InvalidArguments, text).reason("point_outside_desktop");
    }
    if error.is::<super::element::ElementBoundsUnusable>() {
        let reason = "element_bounds_unavailable";
        return Refusal::new(RefusalCode::ElementNotVisible, text).reason(reason);
    }
    if error.is::<crate::input::PopupKeyboardGrab>() {
        return Refusal::background(text).reason("popup_keyboard_grab");
    }
    if error.is::<super::sent::BackgroundPointerFailed>() {
        return Refusal::background(text).reason("background_pointer_failed");
    }
    // KWin's input gate reports what it held back, or that it can't tell.
    for reason in ["input_interrupted", "input_unverified"] {
        if let Some(detail) = text.strip_prefix(reason) {
            let detail = detail.trim_start_matches([':', ' ']).to_owned();
            return Refusal::uncertain(detail).reason(reason);
        }
    }
    if text.contains("stopped after") {
        return Refusal::uncertain(format!("{error:#}"));
    }
    Refusal::failed(format!("{error:#}"))
}

/// The published reason of a foreground failure tells one that sent nothing
/// from one that ended between two events, when some of them may be out.
fn foreground_refusal(text: &str) -> Refusal {
    let timed_out = text.starts_with(CODE_TIMEOUT);
    let detail = text.split_once(':').map_or(text, |(_, detail)| detail);
    let detail = detail.trim();
    let detail = detail
        .strip_suffix("; no input was sent")
        .unwrap_or(detail)
        .to_owned();
    let refusal = Refusal::new(RefusalCode::ForegroundUnavailable, detail);
    if timed_out {
        let before_input = text.contains("activation");
        let effect = if before_input {
            Effect::Refused
        } else {
            Effect::Uncertain
        };
        refusal.reason("foreground_timeout").effect(effect)
    } else if text.contains("lost focus") || text.contains("focus left the guarded window") {
        refusal
            .reason("foreground_changed")
            .effect(Effect::Uncertain)
    } else {
        refusal
    }
}

/// What a bounded input worker returned.
pub(crate) fn worked<T>(outcome: Result<Result<T>, tokio::task::JoinError>) -> Result<T, Refusal> {
    outcome.map_err(Refusal::task)?.map_err(input_refusal)
}

/// The object a token observed no longer answers, so the token is stale.
/// Nothing reached that object, and nothing else takes its place.
pub(crate) fn stale_element(index: usize, error: &Error) -> Option<Refusal> {
    let full = format!("{error:#}");
    // Match only genuine vanished-object / vanished-peer errors. Do NOT match
    // `org.freedesktop.DBus.Error.UnknownMethod`, which live AT-SPI widgets
    // return when they simply lack a queried interface.
    let dead_dbus_object = [
        "org.freedesktop.DBus.Error.UnknownObject",
        "org.freedesktop.DBus.Error.ServiceUnknown",
        "org.freedesktop.DBus.Error.NameHasNoOwner",
        "Object does not exist at path",
        "object does not exist at path",
        "cached element is gone",
        "cached element unreachable",
    ]
    .iter()
    .any(|marker| full.contains(marker));
    let gone = error.is::<crate::atspi::native::CachedElementGone>() || dead_dbus_object;
    gone.then(|| {
        let detail = format!("element [{index}] is gone ({error})");
        Refusal::new(RefusalCode::StaleElementToken, detail)
    })
}

/// Why input into the element `index` failed. Its token may be stale, and an
/// accessibility call that was sent and did not answer
/// ([`crate::atspi::InputMayHaveLanded`]) may have worked: nobody may send it
/// again unread.
pub(crate) fn element_refusal(index: Option<usize>, error: Error) -> Refusal {
    if crate::atspi::input_may_have_landed(&error) {
        return may_have_landed(&error);
    }
    index
        .and_then(|index| stale_element(index, &error))
        .unwrap_or_else(|| input_refusal(error))
}

pub(crate) fn may_have_landed(error: &Error) -> Refusal {
    let cause = error.to_string();
    DeliveryOutcome::sent(ActionTransport::LinuxAtSpiAction, ActualDelivery::Unknown)
        .detail(cause.clone())
        .lost(cause)
}

/// A GTK edit can schedule a modal from the changed signal, whether the
/// client inserted text or replaced the value. Keep a missing edit route
/// distinct from a guard or worker failure. Only the former allows fallback.
pub(crate) async fn atspi_write<T: Send + 'static>(
    label: &'static str,
    budget: Duration,
    delivery: DeliveryMode,
    pid: u32,
    window: u64,
    write: impl FnOnce(Request<'_>) -> Result<T> + Send + 'static,
) -> Result<(Result<T>, Option<FocusGuardReport>), Refusal> {
    let outcome = crate::input::action::spawn_blocking_bounded(label, budget, move |req| {
        if !delivery.is_foreground()
            && crate::desktop::desktop() == crate::desktop::Desktop::X11
            && crate::input::targeted::synthetic_input_ignored_by(pid) == Some("GTK3")
        {
            crate::input::focus_guard::accessibility(req, pid, window, || Ok(write(req)))
        } else {
            Ok((write(req), None))
        }
    })
    .await;
    worked(outcome)
}

/// Say this beside the answer, whichever it is.
pub(crate) fn cautioned(
    result: Result<DeliveryOutcome, Refusal>,
    caution: Option<String>,
) -> Result<DeliveryOutcome, Refusal> {
    match (result, caution) {
        (Ok(sent), caution) => Ok(sent.noted(caution)),
        (Err(refusal), Some(caution)) => {
            // Core writes it as a clause of its own sentence.
            Err(refusal.beside(caution.trim_end_matches('.').to_owned()))
        }
        (result, None) => result,
    }
}

/// Tell the caller when the element action it just sent is still running:
/// the app then answers no accessibility read and must get no key (#7931).
pub(crate) async fn note_action_still_running(
    result: Result<DeliveryOutcome, Refusal>,
    pid: u32,
) -> Result<DeliveryOutcome, Refusal> {
    let running = crate::atspi::native::action_still_running(pid, ACTION_RETURN_WAIT).await;
    cautioned(result, running.then(|| notes::STILL_RUNNING.to_owned()))
}

/// The accessibility step was accepted and changed nothing that can be seen.
/// Wayland's pointer reaches a window only in the foreground.
pub(crate) fn no_other_way(sent: DeliveryOutcome) -> DeliveryOutcome {
    let way = if crate::wayland::is_wayland() {
        EscalationKind::RetryWithForegroundDelivery
    } else {
        EscalationKind::RetryWithPixelTarget
    };
    sent.effect(ActionEffect::SuspectedNoop)
        .escalate(way, "the accessibility action showed no effect")
}

/// Every pixel action reports the point it resolved, success or refusal, so
/// that a mistaken coordinate frame is visible.
pub(crate) fn at_pixel(
    result: Result<DeliveryOutcome, Refusal>,
    window: (i32, i32),
    screen: Option<(i32, i32)>,
) -> Result<DeliveryOutcome, Refusal> {
    match (result, screen) {
        (Ok(sent), Some((x, y))) => Ok(sent.at(f64::from(x), f64::from(y))),
        (Err(refusal), screen) => Err(refusal.at(PixelPoint { window, screen })),
        (sent, None) => sent,
    }
}

/// The Wayland pointer routes carry no keyboard modifier state.
pub(crate) fn unmodified_only(delivery: DeliveryMode) -> Refusal {
    let code = if delivery.is_foreground() {
        RefusalCode::ForegroundUnavailable
    } else {
        RefusalCode::BackgroundUnavailable
    };
    Refusal::new(code, "the Wayland pointer route can't hold a modifier key")
        .reason("modified_pointer_unavailable")
}

pub(crate) fn invalid(detail: &'static str) -> Refusal {
    Refusal::new(RefusalCode::InvalidArguments, detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_foreground_refusal_says_what_may_be_sent() {
        for (text, reason, effect) in [
            (
                "foreground_unavailable: window 0x5 is not active; no input was sent",
                None,
                Effect::Refused,
            ),
            (
                "foreground_unavailable: focus left the guarded window",
                Some("foreground_changed"),
                Effect::Uncertain,
            ),
            (
                "foreground_timeout: activation deadline passed",
                Some("foreground_timeout"),
                Effect::Refused,
            ),
            (
                "foreground_timeout: click did not complete within 12s",
                Some("foreground_timeout"),
                Effect::Uncertain,
            ),
        ] {
            let refusal = input_refusal(Error::msg(text));
            assert!(refusal.is(RefusalCode::ForegroundUnavailable));
            let fault = refusal.fault().unwrap();
            assert_eq!((fault.reason, fault.effect), (reason, effect), "{text}");
            assert!(!fault.detail.contains("no input was sent"));
        }
        let typed = crate::wayland::type_text_focused(Request::default(), "abc\u{8}");
        let said = input_refusal(typed.unwrap_err()).to_string();
        assert!(said.contains("U+0008"), "{said}");
    }

    #[test]
    fn a_missing_uinput_device_is_a_background_refusal_with_its_setup() {
        let refusal = input_refusal(crate::input::uinput_unavailable("synthetic failure"));
        assert_eq!(refusal.code(), "background_unavailable");
        assert!(refusal.to_string().contains("/dev/uinput"), "{refusal}");
    }

    #[test]
    fn input_that_may_have_landed_is_reported_without_a_retry_hint() {
        let sent = crate::atspi::InputMayHaveLanded("InsertText did not answer in time".into());
        let refusal = element_refusal(Some(1), sent.into());
        assert!(!refusal.to_string().contains("delivery_mode"), "{refusal}");
        let fault = refusal.fault().unwrap();
        assert_eq!(fault.effect, Effect::Uncertain);
        assert!(fault.escalation.is_none());
        let mode = fault.sent.as_ref().unwrap().actual_delivery;
        assert_eq!(mode, Some(ActualDelivery::Unknown));
    }

    #[test]
    fn out_of_bounds_desktop_and_dead_atspi_dbus_objects_map_to_clean_refusals() {
        let oob = crate::wayland::layout::PointOutsideDesktop {
            x: 2400,
            y: -20,
            bounds: (0, 0, 1920, 1080),
        };
        let refusal = input_refusal(oob.into());
        assert_eq!(refusal.code(), "invalid_arguments");
        assert_eq!(
            refusal.fault().and_then(|f| f.reason),
            Some("point_outside_desktop")
        );

        for vanished in [
            "org.freedesktop.DBus.Error.UnknownObject: Object does not exist at path '/org/a11y/atspi/accessible/99'",
            "org.freedesktop.DBus.Error.ServiceUnknown: The name :1.42 was not provided by any .service files",
            "org.freedesktop.DBus.Error.NameHasNoOwner: Could not get owner of name ':1.42'",
        ] {
            let stale = element_refusal(Some(4), Error::msg(vanished));
            assert_eq!(
                stale.code(),
                "stale_element_token",
                "expected stale_element_token for {vanished}"
            );
        }
    }

    #[test]
    fn unknown_method_on_live_atspi_widget_is_not_classified_as_stale_element() {
        let err = Error::msg(
            "org.freedesktop.DBus.Error.UnknownMethod: Method \"SetTextContents\" with signature \"s\" on interface \"org.a11y.atspi.EditableText\" doesn't exist",
        );
        assert!(
            stale_element(4, &err).is_none(),
            "UnknownMethod on a live widget must not be treated as StaleElementToken"
        );
        let refusal = element_refusal(Some(4), err);
        assert_ne!(refusal.code(), "stale_element_token");
    }
}

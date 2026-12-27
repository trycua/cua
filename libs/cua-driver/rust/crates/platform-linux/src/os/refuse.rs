// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a native step that failed, or that may have landed, means for the
//! caller.

use super::reach::ACTION_RETURN_WAIT;
use crate::{
    input::{
        delivery::{no_actuator, DeliveryMode},
        foreground::{self, CODE_TIMEOUT},
        Request,
    },
    wayland::{agent_seat, compositor, NOTHING_TYPED},
};
use anyhow::{Error, Result};
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery},
    os_backend::{
        BadArgument, Caution, Cover, DeliveryOutcome, Event, FocusGuardReport, InputFault,
        NoForeground, Note, PixelPoint, Refusal, Setup, Unreachable,
    },
};
use std::time::Duration;

/// Why input failed. Everything without a reason of its own keeps its full
/// error chain in the text.
pub(crate) fn input_refusal(error: Error) -> Refusal {
    let text = error.to_string();
    if crate::input::is_uinput_unavailable(&error) {
        // The focus-free real-input route exists but this process cannot open
        // /dev/uinput, which the operator can change.
        let foreground = agent_seat::foreground_input_available();
        return no_actuator(text, foreground, vec![Setup::Uinput]).into();
    }
    if let Some(refusal) = cua_driver_core::screen_lock::refusal_from_message(&text) {
        return refusal;
    }
    if foreground::error_code(&error).is_some() {
        return foreground_refusal(&text);
    }
    if let Some(over) = error.downcast_ref::<crate::input::TargetOccluded>() {
        return InputFault::Occluded {
            event: Event::Click,
            window: over.target_window,
            pid: None,
            screen: (f64::from(over.x), f64::from(over.y)),
            same_app: false,
            by: Cover {
                window: over.covering_window,
                pid: over.covering_pid,
                app: None,
                title: Some(over.covering_title.clone()),
                layer: None,
                bounds: None,
                host: None,
            },
        }
        .into();
    }
    if let Some(grab) = error.downcast_ref::<crate::input::PopupKeyboardGrab>() {
        return InputFault::KeyboardGrabbed {
            popup: grab.popup.window,
            detail: grab.to_string(),
            owner: grab.focus_owner,
        }
        .into();
    }
    if let Some(outside) = error.downcast_ref::<crate::input::PointOutsideWindow>() {
        let (x, y, width, height) = outside.bounds;
        return InputFault::PointOutside {
            window: outside.target_window,
            screen: (outside.screen_x, outside.screen_y),
            at: (outside.window_x, outside.window_y),
            bounds: [x, y, width as i32, height as i32],
        }
        .into();
    }
    if let Some(unusable) = error.downcast_ref::<super::element::ElementBoundsUnusable>() {
        return InputFault::Element {
            tool: "click",
            why: Unreachable::NoBounds {
                index: unusable.index,
                reason: unusable.to_string(),
                action_error: None,
            },
        }
        .into();
    }
    if let Some(failed) = error.downcast_ref::<super::sent::BackgroundPointerFailed>() {
        let detail = failed.0.clone();
        return InputFault::Pointer { detail }.into();
    }
    Refusal::failed(format!("{error:#}"))
}

fn foreground_refusal(text: &str) -> Refusal {
    let timed_out = text.starts_with(CODE_TIMEOUT);
    let detail = text.split_once(':').map_or(text, |(_, detail)| detail);
    let detail = detail.trim().to_owned();
    let way = if text.ends_with(NOTHING_TYPED) {
        Some("Use set_value on the element, or clipboard_write and then press_key ctrl+v.")
    } else if timed_out {
        None
    } else {
        compositor::refusal_suggestion(text)
    };
    if let Some(way) = way {
        let way = way.to_owned();
        return InputFault::NoForegroundRoute { detail, way }.into();
    }
    let why = if timed_out {
        NoForeground::TimedOut
    } else if text.contains("lost focus") || text.contains("focus left the guarded window") {
        // Seen between two events: some of them may be out.
        NoForeground::Changed
    } else {
        NoForeground::Refused
    };
    InputFault::Foreground {
        why,
        detail,
        window: None,
        restored: true,
    }
    .into()
}

/// Why input addressed to the desktop, and to no window, failed.
pub(crate) fn desktop_refusal(error: Error) -> Refusal {
    if foreground::error_code(&error).is_some() {
        return input_refusal(error);
    }
    Refusal::Failed(error)
}

/// What a bounded input worker returned.
pub(crate) fn worked<T>(outcome: Result<Result<T>, tokio::task::JoinError>) -> Result<T, Refusal> {
    outcome.map_err(Refusal::task)?.map_err(input_refusal)
}

/// The object a token observed no longer answers, so the token is stale.
/// Nothing reached that object, and nothing else takes its place.
pub(crate) fn stale_element(tool: &'static str, index: usize, error: &Error) -> Option<Refusal> {
    let gone = error.is::<crate::atspi::native::CachedElementGone>();
    gone.then(|| {
        let why = Unreachable::Gone {
            index: Some(index),
            detail: error.to_string(),
        };
        InputFault::Element { tool, why }.into()
    })
}

/// Why input into the element `index` failed. Its token may be stale.
pub(crate) fn element_refusal(tool: &'static str, index: Option<usize>, error: Error) -> Refusal {
    index
        .and_then(|index| stale_element(tool, index, &error))
        .unwrap_or_else(|| input_refusal(error))
}

/// A sent accessibility call that failed or did not answer
/// ([`crate::atspi::InputMayHaveLanded`]): nobody may send it again unread.
pub(crate) fn may_have_landed(transport: ActionTransport, error: &Error) -> Refusal {
    let cause = error.to_string();
    DeliveryOutcome::sent(transport, ActualDelivery::Unknown)
        .detail(cause.clone())
        .lost(cause)
}

pub(crate) fn click_may_have_landed(error: &Error) -> Refusal {
    may_have_landed(ActionTransport::LinuxAtSpiAction, error)
}

pub(crate) fn text_may_have_landed(error: &Error) -> Refusal {
    may_have_landed(ActionTransport::LinuxAtSpiValue, error)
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
    caution: Option<Caution>,
) -> Result<DeliveryOutcome, Refusal> {
    match (result, caution) {
        (Ok(sent), Some(caution)) => Ok(sent.note(Note::Caution(caution))),
        (Err(refusal), Some(caution)) => Err(refusal.beside(caution)),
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
    cautioned(
        result,
        running.then_some(Caution::ActionStillRunning { pid }),
    )
}

/// Every pixel action reports the point it resolved, success or refusal, so
/// that a mistaken coordinate frame is visible.
pub(crate) fn at_pixel(
    result: Result<DeliveryOutcome, Refusal>,
    window: (i32, i32),
    screen: Option<(i32, i32)>,
) -> Result<DeliveryOutcome, Refusal> {
    match result {
        Ok(sent) => Ok(match screen {
            Some((x, y)) => sent.at(f64::from(x), f64::from(y)),
            None => sent,
        }),
        Err(refusal) => {
            let refusal = match refusal {
                Refusal::Failed(error) => InputFault::Native(error.to_string()).into(),
                refusal => refusal,
            };
            Err(refusal.at(PixelPoint { window, screen }))
        }
    }
}

pub(crate) fn window_required(tool: &'static str) -> Refusal {
    BadArgument::WindowIdRequired { tool }.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::protocol::ToolResult;
    use serde_json::{json, Value};

    fn fields(refusal: Refusal) -> Value {
        ToolResult::from(refusal).structured_content.unwrap()
    }

    #[test]
    fn a_refused_text_says_why_instead_of_blaming_a_window() {
        let error = crate::wayland::type_text_focused(Request::default(), "abc\u{8}").unwrap_err();
        let refused = fields(input_refusal(error));
        assert_eq!(refused["code"], "foreground_unavailable");
        assert_eq!(
            refused["detail"],
            "control character U+0008 cannot be typed; nothing was typed"
        );
        let way = refused["suggestion"].as_str().unwrap();
        assert!(way.contains("set_value"), "{way}");
    }

    #[test]
    fn a_foreground_refusal_keeps_its_way_on_and_what_may_be_sent() {
        for (text, code, effect, way) in [
            (
                "foreground_unavailable: the niri layout changed after the get_desktop_state \
                 screenshot, so its pixels may be elsewhere now; take a new screenshot",
                "foreground_unavailable",
                "refused",
                "Take a new screenshot",
            ),
            (
                "foreground_unavailable: window 0x5 is not active; no input was sent",
                "foreground_unavailable",
                "refused",
                "Call bring_to_front",
            ),
            (
                "foreground_unavailable: focus left the guarded window",
                "foreground_changed",
                "unverifiable",
                "Input was sent",
            ),
            (
                "foreground_timeout: activation deadline passed",
                "foreground_timeout",
                "none",
                "Take a screenshot",
            ),
        ] {
            let refused = fields(input_refusal(Error::msg(text)));
            assert_eq!(refused["code"], code);
            assert_eq!(refused["effect"], effect, "{text}");
            assert!(refused["suggestion"].as_str().unwrap().starts_with(way));
        }
    }

    #[test]
    fn a_missing_uinput_device_is_a_background_refusal_with_its_setup() {
        let error = crate::input::uinput_unavailable("synthetic failure");
        let refusal = input_refusal(error);
        assert_eq!(refusal.code().as_deref(), Some("background_unavailable"));
        assert!(refusal.to_string().contains("/dev/uinput"), "{refusal}");
    }

    #[test]
    fn input_that_may_have_landed_is_reported_without_a_retry_hint() {
        let sent = Error::new(crate::atspi::InputMayHaveLanded(
            "EditableText.InsertText did not answer in time".into(),
        ));
        for refusal in [click_may_have_landed(&sent), text_may_have_landed(&sent)] {
            let text = refusal.to_string();
            assert!(!text.contains("delivery_mode"), "{text}");
            let lost = fields(refusal);
            // The public action contract: effect unknown to the driver, no
            // delivered count claimed.
            assert_eq!(lost["effect"], "unverifiable");
            assert_eq!(lost["route"], "accessibility");
            assert_eq!(lost["delivery"], json!({"mode": "unknown"}));
            for invites in ["refusal", "escalation", "suggestion", "code"] {
                assert!(lost.get(invites).is_none(), "{lost}");
            }
        }
    }
}

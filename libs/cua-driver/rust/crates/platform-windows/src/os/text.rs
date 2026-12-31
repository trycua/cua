// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `type_text`: written through UI Automation, posted as characters, or sent
//! through the system input queue.

use super::{
    blocking, in_front, on_desktop, posted,
    target::{Target, UNCONFIRMED},
    Native,
};
use crate::focus::{Front, Fronted, Purpose};
use crate::input::{
    delivery::{self, Event},
    keyboard, NoActivateGuard,
};
use crate::terminal::TypeTextPolicy;
use crate::uia::{
    focused_document::{try_type_focused_document_append, FocusedDocumentTypeOutcome},
    snapshot::RetainedElement,
    text::{read_element_value, read_focused_value, ValueAttempt, ValueReadback},
};
use crate::unfocused_text::{decide_untargeted_text_route, UntargetedTextRoute};
use cua_driver_core::os::Sent;
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery, EscalationKind, EvidenceKind},
    desktop_state::spawn_blocking,
    os::{notes, Aimed, Attempt, DeliveryOutcome, Input, Refusal, RefusalCode, Text},
    pacing,
    typed_text::{retype_dropped_tail, typed_text_observed},
};

pub(crate) struct Aim {
    target: Target,
    /// Where a click gives the element the focus, if UI Automation can't.
    at: Option<(i32, i32)>,
    /// Keeps the window from activating until background text is in.
    still: Option<NoActivateGuard>,
}

type Act = Aimed<Native, Text, Aim>;

impl Native {
    pub(super) async fn send_text(&self, input: Input<Self, Text>) -> Sent {
        if input.desktop {
            return self.text_screen(input).await;
        }
        let mut act = Aimed::prepare(self, input, Self::text_aim, Self::text_show).await?;
        act.focus(self).await?;
        if let Attempt::Done(sent) = self.control_insert_text(&mut act).await? {
            return Ok(sent);
        }
        act.deliver(self, Self::text_front, Self::bg_text, Self::fg_text)
            .await
    }

    async fn text_screen(&self, input: Input<Self, Text>) -> Result<DeliveryOutcome, Refusal> {
        let window = crate::input::mouse::foreground_window()?;
        self.show_keys(&input.call, window, None);
        let text = input.action.text;
        if input.point.is_none() {
            let mode = ActualDelivery::NotApplicable;
            if let Attempt::Done(typed) = append_to_focused(window, None, mode, &text).await? {
                return Ok(typed);
            }
        }
        blocking(move || {
            let front = Fronted::keep(window)?;
            keyboard::send_text(&front, &text, pacing::DEFAULT_DELAY_MS, || Ok(()))
        })
        .await??;
        Ok(on_desktop())
    }

    async fn text_aim(&self, input: &Input<Self, Text>) -> Result<Aim, Refusal> {
        let target = Target::of(input).await?;
        target.refuse_unready(true).await?;
        let (hwnd, element) = (target.hwnd, target.element());
        let background = input.call.delivery.is_background();
        if element.is_none() && background && input.point.is_none() {
            target.refuse_if_window_unanswered().await?;
        }

        // Native ConsoleHost can accept every synthesized Unicode event while
        // dropping the text at the prompt (observed on Windows 11 ARM64).
        // Classify terminal delivery in both modes so an explicit foreground
        // retry cannot bypass the hard refusal.
        match crate::terminal::type_text_policy(hwnd, !background) {
            TypeTextPolicy::Unsupported => {
                let detail = "ConsoleHost takes text without passing it to the prompt; use a \
                              process or PTY tool";
                let refusal = target.refusal(RefusalCode::FacilityUnavailable, detail);
                return Err(refusal.reason("input_delivery_unavailable"));
            }
            TypeTextPolicy::ForegroundRequired => {
                return Err(delivery::dropped(hwnd, Event::Text));
            }
            TypeTextPolicy::Supported => {}
        }

        // A renderer ValuePattern write changes the value without supplying the
        // InputEvent payload that event-driven editors consume. Refuse before
        // SetValue; explicit set_value and foreground input remain separate.
        //
        // Refuse known background drops before the final WM_CHAR path. WPF is
        // conditional: indexed text still has a working UIA ValuePattern route,
        // while unindexed text would be posted to the top-level and disappear.
        let in_page = || {
            element.is_some_and(|element| element.in_web_content)
                && crate::input::has_chromium_descendant(hwnd)
        };
        if background
            && (in_page()
                || !delivery::posted_input_reaches(hwnd, Event::Text)
                || (element.is_none() && delivery::is_wpf_target_window(hwnd)))
        {
            return Err(delivery::dropped(hwnd, Event::Text));
        }
        Ok(Aim {
            target,
            at: None,
            still: None,
        })
    }

    async fn text_show(&self, act: &Act) {
        let (call, target) = (&act.input.call, &act.aim.target);
        if let Some(element) = target.element() {
            self.pin(call, target.hwnd);
            let visual = super::target::cursor_point_in_window(
                target.hwnd,
                element.center,
                element.rect.is_some(),
            );
            self.glide(call, visual);
        } else if act.input.point.is_none() {
            // Untargeted text still gives a named session visible feedback:
            // its remembered position, or the window centre on the first action.
            self.show_keys(call, target.hwnd, None);
        }
    }

    fn text_front(&self, act: &Act) -> Option<Front> {
        act.aim.target.front(Purpose::Keys)
    }
}

impl Native {
    /// PostMessage WM_CHAR doesn't reach modern XAML / WinUI3 hosts
    /// (CUA-543), so a background element gets UIA ValuePattern.SetValue first:
    /// it works for WPF / WinForms / UWP / XAML and many web inputs, and sets
    /// the value through the accessibility channel. A foreground call without
    /// an element appends to the focused document, if it is one that can be
    /// read back.
    async fn control_insert_text(&self, act: &mut Act) -> Result<Attempt, Refusal> {
        let Aimed { input, aim } = act;
        let (target, text) = (&aim.target, input.action.text.as_str());
        if input.call.delivery.is_background() {
            // SetWindowLongPtr can block on a hung app. Aiming probed it first.
            aim.still = Some(target.hold_inactive().await?);
            self.pin(&input.call, target.hwnd);
            let Some(element) = target.element() else {
                return Ok(Attempt::Fallback);
            };
            target.refuse_blocked()?;
            let visual = super::target::cursor_point_in_window(
                target.hwnd,
                element.center,
                element.rect.is_some(),
            );
            self.pulse(&input.call, visual);
            return write_through_uia(element, target.hwnd, text).await;
        }
        if let Some(element) = target.element() {
            target.refuse_blocked()?;
            let (target, center) = (target.clone(), element.center);
            let resolve = blocking(move || target.onscreen(center));
            aim.at = Some(resolve.await??);
        } else if input.point.is_none() {
            let mode = ActualDelivery::Foreground;
            return append_to_focused(target.hwnd, Some(target.pid), mode, text).await;
        }
        Ok(Attempt::Fallback)
    }

    async fn bg_text(&self, act: Act) -> Result<DeliveryOutcome, Refusal> {
        let Aimed { input, aim } = act;
        let clicked = input.point.is_some();
        let Text { text, delay_ms, .. } = input.action;
        let delay_ms = pacing::delay(delay_ms);
        blocking(move || post_characters(&aim, clicked, &text, delay_ms)).await?
    }

    /// SendInput Unicode lands on VCL/LibreOffice document grids and other
    /// targets where PostMessage WM_CHAR is silently dropped.
    fn fg_text(&self, front: &Fronted, act: &Act) -> Result<DeliveryOutcome, Refusal> {
        let Aim { target, at, .. } = &act.aim;
        let Text { text, delay_ms, .. } = &act.input.action;
        let focus = || target.focus(front, *at);
        keyboard::send_text(front, text, pacing::delay(*delay_ms), focus)?;
        Ok(in_front())
    }
}

/// Insert the text into the element's value, if it has a writable one.
async fn write_through_uia(
    element: &RetainedElement,
    hwnd: u64,
    text: &str,
) -> Result<Attempt, Refusal> {
    let (field, text) = (element.clone(), text.to_owned());
    let attempt = spawn_blocking(move || crate::uia::text::insert(&field, hwnd, &text));
    let lost = |error| Refusal::uncertain(format!("the UIA write task failed: {error}"));
    let write = match attempt.await.map_err(lost)? {
        None => return Ok(Attempt::Fallback),
        Some(ValueAttempt::Unreadable) => return Err(delivery::dropped(hwnd, Event::Text)),
        Some(ValueAttempt::Written(write)) => write,
    };
    let provider_failed = write.provider_failed;
    let field = element.clone();
    let seen = spawn_blocking(move || write.read_back(&field))
        .await
        .unwrap_or(ValueReadback::Pending);
    // On Electron/Chromium web inputs the UIA layer accepts a
    // `ValuePattern.SetValue` and echoes it straight back through
    // `ValuePattern.CurrentValue` while the renderer/DOM never observes it, so
    // there a read-back proves nothing. The window class tells: every Electron
    // host exposes `Chrome_WidgetWin_*`.
    let echo = seen == ValueReadback::Confirmed && crate::input::is_chromium_target_window(hwnd);
    let confirmed = seen == ValueReadback::Confirmed && !echo;
    let written = value_written(confirmed, ActualDelivery::Background);
    Ok(Attempt::Done(if confirmed {
        written
    } else if provider_failed {
        written.detail("SetValue returned an error and may have applied the text")
    } else if echo {
        // The UIA echo is a renderer-focus problem, not an activation
        // one: the element px action is the next rung.
        written.note(notes::SHOWS_LATER).escalate(
            EscalationKind::RetryWithPixelTarget,
            "type again with x,y of the field, which gives it the focus first",
        )
    } else if seen == ValueReadback::CaretUnknown {
        written.note("The text went to the end: the field did not say where its caret was.")
    } else {
        written.detail("the provider may publish its new value after this call returns")
    }))
}

/// Legacy Win32 / GDI / Chromium-IME — PostMessage WM_CHAR, no focus steal.
///
/// WM_CHAR is silently dropped by some focused targets (notably a
/// VCL/LibreOffice Calc grid not in cell-edit mode), and PostMessage reports
/// success regardless. So the element's UIA value is read before and after.
fn post_characters(
    aim: &Aim,
    clicked: bool,
    text: &str,
    delay_ms: u64,
) -> Result<DeliveryOutcome, Refusal> {
    let target = &aim.target;
    let (pid, hwnd, element) = (target.pid, target.hwnd, target.element());
    // Resolved once, before the first post: the text itself can
    // move focus or change which controls are usable.
    let route = decide_untargeted_text_route(
        clicked || element.is_some(),
        hwnd,
        || {
            crate::input::is_chromium_target_window(hwnd)
                || crate::input::has_chromium_descendant(hwnd)
        },
        || keyboard::probe_unfocused_text_target(hwnd, pid),
    );
    let inferred = match route {
        UntargetedTextRoute::Refuse(why) => return Err(Refusal::from(why).target(pid, hwnd)),
        UntargetedTextRoute::DirectUnfocusedControl(control) => Some(control),
        UntargetedTextRoute::UseFrame => None,
    };
    // Prefer a focus-independent read of the *specific* element when the call
    // names one; only fall back to the (flaky, focus-dependent) system focused
    // element when typing into "whatever is focused" with no element_token. An
    // inferred control does not have focus, so the focused element is another
    // one: leave that text unverified.
    let read = || match element {
        Some(element) => read_element_value(element),
        None if inferred.is_some() => None,
        None => read_focused_value(pid, hwnd),
    };
    // An element with its own child HWND gets the text directly:
    // with no active window in the session the frame has no
    // focused descendant, and text posted to it is dropped (#6104).
    // Embedded WebView content needs its renderer's focused child instead.
    let exact = element
        .and_then(RetainedElement::native_window_handle)
        .filter(|&native| {
            native != hwnd && !target.in_embedded_webview(Some(native)) && target.holds(native)
        });
    let post = |text: &str, delay: u64| match exact.or(inferred) {
        Some(control) => keyboard::post_type_text_to_hwnd_with_delay(control, text, delay),
        None => keyboard::post_type_text_with_delay(hwnd, text, delay),
    };
    let before = read();
    // A target that took only part of the batch gets the rest one
    // paced key at a time.
    let (result, after) = retype_dropped_tail(
        before.as_deref(),
        text,
        post(text, delay_ms),
        read,
        |tail| post(tail, delay_ms.max(pacing::TAIL_DELAY_MS)),
    );
    result?;
    let sent = posted();
    // "Couldn't read the field" is NOT the same as "the text didn't land":
    // UIA's GetFocusedElement is system-wide, so when the target isn't the
    // foreground app it cannot be read back even though the text may have
    // landed fine. A changed value containing the requested text is useful
    // evidence, but the insertion point is unknowable on WM_CHAR. Keep the
    // action unverifiable so callers prove final state from a fresh snapshot
    // before any retry.
    if typed_text_observed(before.as_deref(), after.as_deref(), text) {
        return Ok(sent.detail("the field contains the text; the insertion point is unknown"));
    }
    let sent = match (before, after) {
        (Some(before), Some(after)) if before == after => sent.note(notes::NOTHING_CHANGED),
        (Some(_), Some(_)) => sent.detail("the field changed and does not contain the text"),
        _ => sent.detail("the field could not be read back"),
    };
    Ok(sent.escalate(EscalationKind::RetryWithForegroundDelivery, UNCONFIRMED))
}

/// A UIA value write; `verified` when the target reads it back.
fn value_written(verified: bool, mode: ActualDelivery) -> DeliveryOutcome {
    let written = DeliveryOutcome::sent(ActionTransport::WindowsUiaValue, mode);
    let written = written.by("UIA ValuePattern");
    if verified {
        let kind = EvidenceKind::AccessibilityReadback;
        written.verified(kind, "the field reads back with the text")
    } else {
        written
    }
}

/// [`Attempt::Fallback`] when the focused element is no document this can
/// append to.
async fn append_to_focused(
    hwnd: u64,
    expected_pid: Option<u32>,
    mode: ActualDelivery,
    text: &str,
) -> Result<Attempt, Refusal> {
    if crate::input::is_chromium_target_window(hwnd) {
        return Ok(Attempt::Fallback);
    }
    let text = text.to_owned();
    let typed = spawn_blocking(move || try_type_focused_document_append(hwnd, expected_pid, &text));
    let unknown = FocusedDocumentTypeOutcome::Unknown("focused UIA task failed");
    Ok(Attempt::Done(match typed.await.unwrap_or(unknown) {
        FocusedDocumentTypeOutcome::NotApplicable => return Ok(Attempt::Fallback),
        FocusedDocumentTypeOutcome::Unanswered => {
            let detail = "the app did not answer UI Automation in time";
            return Err(Refusal::new(RefusalCode::AppUnresponsive, detail));
        }
        FocusedDocumentTypeOutcome::Confirmed => value_written(true, mode),
        FocusedDocumentTypeOutcome::Unknown(stage) => {
            let detail = format!("the document may hold the text: {stage}");
            value_written(false, mode).detail(detail)
        }
    }))
}

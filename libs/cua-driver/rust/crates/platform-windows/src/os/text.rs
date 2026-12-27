// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `type_text`: written through UI Automation, posted as characters, or sent
//! through the system input queue.

use super::{
    backend::Native,
    target::{
        background_guard, element_in_embedded_webview, focus_cached_element_for_foreground,
        input_window, native_parent, native_target_in_window, pin_overlay_above,
        position_keyboard_cursor, refuse_blocked_window, refuse_if_disabled,
        refuse_if_window_unanswered, resolve_cursor_key, resolve_onscreen_point_with_scroll,
        silent,
    },
};
use crate::foreground_error::foreground_input_error;
use crate::input::{delivery, keyboard};
use crate::terminal::TypeTextPolicy;
use crate::uia::{
    focused_document::{try_type_focused_document_append, FocusedDocumentTypeOutcome},
    snapshot::RetainedElement,
    text::{read_element_value, read_focused_value, ValueAttempt, ValueReadback},
};
use crate::unfocused_text::{decide_untargeted_text_route, UntargetedTextRoute};
use async_trait::async_trait;
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery, EscalationKind, EvidenceKind},
    desktop_state::spawn_blocking,
    element_token::ResolvedElement,
    os_backend::{
        DeliveryOutcome, Event, Input, InputFault, NoBackground, Note, Perform, Refusal, Silent,
        Text,
    },
    pacing,
    typed_text::{retype_dropped_tail, typed_text_observed},
};

/// The window that takes the text.
pub(crate) struct Aim(u64);

#[async_trait]
impl Perform<Text> for Native {
    type Aim = Aim;

    async fn on_screen(&self, input: Input<Self, Text>) -> Result<DeliveryOutcome, Refusal> {
        let hwnd = crate::input::mouse::foreground_window()?;
        position_keyboard_cursor(&self.state, &input.call, hwnd, None).await;
        let text = input.action.text;
        if input.point.is_none() {
            let mode = ActualDelivery::NotApplicable;
            if let Some(typed) = type_into_focused_document(hwnd, None, mode, &text).await? {
                return Ok(typed);
            }
        }
        spawn_blocking(move || keyboard::send_text_synthesized(hwnd, &text))
            .await
            .map_err(Refusal::task)?
            .map_err(|error| foreground_input_error(error, hwnd))?;
        Ok(DeliveryOutcome::untargeted(
            ActionTransport::WindowsSendInput,
        ))
    }

    async fn aim(&self, input: &Input<Self, Text>) -> Result<Aim, Refusal> {
        let element = element(input);
        refuse_if_disabled(input.pid, input.window_id, element, "type_text").await?;
        let hwnd = input_window(input.pid, input.window_id).await?;
        let background = input.call.delivery.is_background();
        if element.is_none() && background && input.point.is_none() {
            refuse_if_window_unanswered(hwnd, "type_text").await?;
        }

        // Native ConsoleHost can accept every synthesized Unicode event while
        // dropping the text at the prompt (observed on Windows 11 ARM64).
        // Classify terminal delivery in both modes so an explicit foreground
        // retry cannot bypass the hard refusal.
        match crate::terminal::type_text_policy(hwnd, !background) {
            TypeTextPolicy::Unsupported => {
                let class = delivery::read_class_name(hwnd);
                return Err(InputFault::ConsoleHost { class }.into());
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
        Ok(Aim(hwnd))
    }

    async fn show(&self, input: &Input<Self, Text>, &Aim(hwnd): &Aim) {
        if let Some(element) = element(input) {
            let cursor = resolve_cursor_key(&input.call);
            let (x, y) = element.center;
            pin_overlay_above(&cursor, hwnd);
            self.state.cursor_registry.aim(&cursor, x.into(), y.into());
        } else if input.point.is_none() {
            // Untargeted text still gives a named session visible feedback:
            // its remembered position, or the window centre on the first action.
            position_keyboard_cursor(&self.state, &input.call, hwnd, None).await;
        }
    }

    /// Automatic routing: the caller need not know the framework.
    ///
    /// PostMessage WM_CHAR doesn't reach modern XAML / WinUI3 hosts
    /// (CUA-543), so an element gets UIA ValuePattern.SetValue first: it works
    /// for WPF / WinForms / UWP / XAML and many web inputs, sets the value
    /// through the accessibility channel (no keystrokes), and the guard blocks
    /// any self-foreground — so it never raises. An element with no writable
    /// ValuePattern gets WM_CHAR (most legacy Win32 EDITs consume it fine
    /// without focus steal).
    async fn behind(
        &self,
        input: Input<Self, Text>,
        Aim(hwnd): Aim,
    ) -> Result<DeliveryOutcome, Refusal> {
        // SetWindowLongPtr can block on a hung app. Aiming probed it first.
        let _guard = background_guard(input.window_id, true).await?;
        let pid = input.pid;
        let cursor = resolve_cursor_key(&input.call);
        // Pin the agent-cursor overlay above the target window so the synthetic
        // cursor stays sandwiched at z+1 of the type target for the full
        // duration of the keystrokes (both XAML/UIA and PostMessage paths).
        pin_overlay_above(&cursor, hwnd);
        let targeted = input.index().is_some() || input.point.is_some();
        let (_, _, element) = input.element.into_parts(None);
        let Text { text, delay_ms, .. } = input.action;
        if let Some(element) = element.as_ref() {
            refuse_blocked_window(pid, hwnd, Some(element), "type_text")?;
            let (x, y) = element.center;
            self.state
                .cursor_registry
                .click(&cursor, x.into(), y.into());
            if let Some(written) = write_through_uia(element, hwnd, &text).await? {
                return Ok(written);
            }
        }
        let delay_ms = pacing::delay(delay_ms);
        let posted = spawn_blocking(move || {
            post_characters(element.as_ref(), targeted, (pid, hwnd), &text, delay_ms)
        });
        let Posted {
            before,
            after,
            observed,
        } = posted.await.map_err(Refusal::task)??;
        let sent = DeliveryOutcome::sent(
            ActionTransport::WindowsPostMessage,
            ActualDelivery::Background,
        );
        // "Couldn't read the field" is NOT the same as "the text didn't land":
        // on Windows, UIA's GetFocusedElement is system-wide (unlike macOS's
        // per-app AXFocusedUIElement), so when the target isn't the foreground
        // app we cannot read it back even though a PostMessage WM_CHAR may
        // have landed fine. Treating unreadable as failure would spuriously
        // push agents to foreground and break the background-first contract. A
        // changed value containing the requested text is useful evidence, but
        // the insertion point is unknowable on WM_CHAR. Keep the action
        // unverifiable so callers prove final state from a fresh snapshot
        // before any retry.
        let sent = match (before, after) {
            (Some(_), Some(_)) if observed => {
                return Ok(
                    sent.detail("the field contains the text; the insertion point is unknown")
                )
            }
            (Some(before), Some(after)) if before == after => sent.note(Note::NothingChanged),
            (Some(_), Some(_)) => sent.detail("the field changed and does not contain the text"),
            _ => sent.detail("the field could not be read back"),
        };
        Ok(sent.escalate(EscalationKind::RetryWithForegroundDelivery, UNCONFIRMED))
    }

    /// SendInput Unicode with a brief foreground swap
    /// ([`keyboard::send_text_synthesized`]), symmetric with press_key's
    /// foreground path. This is the rung that lands on VCL/LibreOffice
    /// document grids and other targets where PostMessage WM_CHAR is
    /// silently dropped. Honest by construction: if the foreground swap is
    /// rejected (daemon not at UIAccess integrity), it returns an error
    /// rather than a false success.
    async fn in_front(
        &self,
        input: Input<Self, Text>,
        Aim(hwnd): Aim,
    ) -> Result<DeliveryOutcome, Refusal> {
        let mode = ActualDelivery::Foreground;
        let point = input.point;
        let (index, _, element) = input.element.into_parts(None);
        let Text { text, delay_ms, .. } = input.action;
        // Resolve the optional click fallback before entering the atomic
        // activation/focus/input transaction. The focus itself happens
        // only after exact top-level foreground is confirmed.
        let focus = match index.zip(element) {
            Some((index, element)) => {
                refuse_blocked_window(input.pid, hwnd, Some(&element), "type_text")?;
                let point = resolve_onscreen_point_with_scroll(
                    Some(&element),
                    hwnd,
                    index,
                    element.center,
                    "type_text",
                    "foreground typing",
                )?;
                Some((index, element, point))
            }
            None => None,
        };
        if focus.is_none() && point.is_none() {
            let typed = type_into_focused_document(hwnd, Some(input.pid), mode, &text).await?;
            if let Some(typed) = typed {
                return Ok(typed);
            }
        }
        let delay_ms = pacing::delay(delay_ms);
        let sent = spawn_blocking(move || {
            keyboard::send_text_synthesized_paced_after_focus(hwnd, &text, delay_ms, || {
                let Some((index, element, point)) = &focus else {
                    return Ok(());
                };
                focus_cached_element_for_foreground(Some(element), hwnd, *index, Some(*point))
            })
        });
        sent.await
            .map_err(Refusal::task)?
            .map_err(|error| foreground_input_error(error, hwnd))?;
        Ok(DeliveryOutcome::sent(
            ActionTransport::WindowsSendInput,
            mode,
        ))
    }
}

/// Why unconfirmed posted text offers the foreground.
const UNCONFIRMED: &str = "retry with delivery_mode:\"foreground\" once a fresh read shows that \
                           the text did not land";

fn element(input: &Input<Native, Text>) -> Option<&RetainedElement> {
    match &input.element {
        ResolvedElement::Element { element, .. } => Some(element),
        ResolvedElement::None => None,
    }
}

/// Insert the text into the element's value. `None` when it has no writable
/// one: nothing was sent.
async fn write_through_uia(
    element: &RetainedElement,
    hwnd: u64,
    text: &str,
) -> Result<Option<DeliveryOutcome>, Refusal> {
    let (field, text) = (element.clone(), text.to_owned());
    let attempt = spawn_blocking(move || crate::uia::text::insert(&field, hwnd, &text));
    let Ok(attempt) = attempt.await else {
        return Err(Refusal::failed(
            "UIA write task failed. The text may have been applied. Take a fresh snapshot before \
             retrying.",
        ));
    };
    let write = match attempt {
        None => return Ok(None),
        Some(ValueAttempt::Unreadable) => return Err(delivery::dropped(hwnd, Event::Text)),
        Some(ValueAttempt::Written(write)) => write,
    };
    let provider_failed = write.provider_failed;
    let field = element.clone();
    let seen = spawn_blocking(move || write.read_back(&field))
        .await
        .unwrap_or(ValueReadback::Pending);
    // SURFACE-AWARE VERIFICATION (mirrors macOS type_text). On
    // Electron/Chromium web inputs the UIA layer accepts a
    // `ValuePattern.SetValue` and echoes it straight back through
    // `ValuePattern.CurrentValue` while the renderer/DOM never observes
    // it — so a read-back "confirm" is a shim echo, not ground truth
    // (the Windows analogue of the Slack-search AX false-confirm).
    // Refuse to claim verified there: the screenshot is the only truth
    // and the next rung is the element px action. Probe ONLY when it
    // would otherwise confirm via the UIA value path, so native UIA
    // types (WPF / WinForms / UWP / XAML) pay nothing. The signal is
    // the window class — Chromium and every Electron host expose
    // `Chrome_WidgetWin_*` (see `is_chromium_target_window`).
    let echo = seen == ValueReadback::Confirmed && crate::input::is_chromium_target_window(hwnd);
    let confirmed = seen == ValueReadback::Confirmed && !echo;
    let written = value_written(confirmed, ActualDelivery::Background).by("UIA ValuePattern");
    Ok(Some(if confirmed {
        written
    } else if provider_failed {
        written.detail("SetValue returned an error and may have applied the text")
    } else if echo {
        // The UIA echo is a renderer-focus problem, not an activation
        // one: the element px action is the next rung.
        written.note(Note::WebEcho).escalate(
            EscalationKind::RetryWithPixelTarget,
            "type again with x,y of the field, which gives it the focus first",
        )
    } else if seen == ValueReadback::CaretUnknown {
        written.note(Note::CaretUnknown)
    } else {
        written.detail("the provider may publish its new value after this call returns")
    }))
}

/// What the field showed around posted characters.
struct Posted {
    before: Option<String>,
    after: Option<String>,
    observed: bool,
}

/// Legacy Win32 / GDI / Chromium-IME — PostMessage WM_CHAR, no focus steal.
///
/// Read-back verification (mirrors macOS type_text): WM_CHAR is silently
/// dropped by some focused targets (notably a VCL/LibreOffice Calc grid
/// not in cell-edit mode), and PostMessage reports success regardless. So
/// snapshot the focused element's UIA value before and after. If the focused
/// element exposes no ValuePattern we can't confirm (conservative:
/// under-claim rather than false-succeed).
fn post_characters(
    element: Option<&RetainedElement>,
    targeted: bool,
    (pid, hwnd): (u32, u64),
    text: &str,
    delay_ms: u64,
) -> Result<Posted, Refusal> {
    // Resolved once, before the first post: the text itself can
    // move focus or change which controls are usable.
    let route = decide_untargeted_text_route(
        targeted,
        hwnd,
        || {
            crate::input::is_chromium_target_window(hwnd)
                || crate::input::has_chromium_descendant(hwnd)
        },
        || keyboard::probe_unfocused_text_target(hwnd, pid),
    );
    let inferred = match route {
        UntargetedTextRoute::Refuse(why) => {
            return Err(NoBackground::UnfocusedText {
                window: hwnd,
                class: delivery::read_class_name(hwnd),
                why,
            }
            .into());
        }
        UntargetedTextRoute::DirectUnfocusedControl(target) => Some(target),
        UntargetedTextRoute::UseFrame => None,
    };
    // Prefer a focus-independent read of the *specific* element when the call
    // names one; only fall back to the (flaky, focus-dependent) system focused
    // element when typing into "whatever is focused" with no element_token. An
    // inferred control does not have focus, and the focused element is scoped
    // only by pid, so it may describe another window: leave that text
    // unverified.
    let read = || match element {
        Some(element) => read_element_value(element),
        None if inferred.is_some() => None,
        None => read_focused_value(pid),
    };
    // An element with its own child HWND gets the text directly:
    // with no active window in the session the frame has no
    // focused descendant, and text posted to it is dropped (#6104).
    let exact = element.and_then(|element| {
        exact_background_text_target(
            element.native_window_handle(),
            hwnd,
            |native| {
                element_in_embedded_webview(
                    Some(native),
                    hwnd,
                    crate::input::is_chromium_target_window,
                    native_parent,
                )
            },
            |native| native_target_in_window(native, hwnd, pid),
        )
    });
    let post = |text: &str, delay: u64| match exact.or(inferred) {
        Some(target) => keyboard::post_type_text_to_hwnd_with_delay(target, text, delay),
        None => keyboard::post_type_text_with_delay(hwnd, text, delay),
    };
    let before = read();
    // A target that took only part of the batch gets the rest one
    // paced key at a time.
    let (posted, after) = retype_dropped_tail(
        before.as_deref(),
        text,
        post(text, delay_ms),
        read,
        |tail| post(tail, delay_ms.max(pacing::TAIL_DELAY_MS)),
    );
    posted?;
    let observed = typed_text_observed(before.as_deref(), after.as_deref(), text);
    Ok(Posted {
        before,
        after,
        observed,
    })
}

/// A UIA value write; `verified` when the target reads it back.
fn value_written(verified: bool, mode: ActualDelivery) -> DeliveryOutcome {
    let outcome = DeliveryOutcome::sent(ActionTransport::WindowsUiaValue, mode);
    if verified {
        outcome.verified(
            EvidenceKind::AccessibilityReadback,
            "the field reads back with the text",
        )
    } else {
        outcome
    }
}

/// The HWND that element-addressed background text is posted to, when the
/// element is a native child control of the admitted window `owner`. `None`
/// keeps the frame route: windowless elements, the frame itself, embedded
/// WebView content (which needs its renderer's focused child), and handles
/// outside the admitted window.
fn exact_background_text_target(
    native: Option<u64>,
    owner: u64,
    in_webview: impl Fn(u64) -> bool,
    in_window: impl Fn(u64) -> bool,
) -> Option<u64> {
    native.filter(|&target| target != owner && !in_webview(target) && in_window(target))
}

#[cfg(test)]
mod exact_text_target_tests {
    use super::exact_background_text_target;

    const OWNER: u64 = 0x100;
    const EDIT: u64 = 0x200;

    #[test]
    fn native_child_control_receives_its_own_text() {
        assert_eq!(
            exact_background_text_target(Some(EDIT), OWNER, |_| false, |h| h == EDIT),
            Some(EDIT)
        );
    }

    #[test]
    fn other_elements_keep_the_frame_route() {
        // Windowless element.
        assert_eq!(
            exact_background_text_target(None, OWNER, |_| false, |_| true),
            None
        );
        // The element is the frame itself.
        assert_eq!(
            exact_background_text_target(Some(OWNER), OWNER, |_| false, |_| true),
            None
        );
        // Embedded WebView content.
        assert_eq!(
            exact_background_text_target(Some(EDIT), OWNER, |_| true, |_| true),
            None
        );
        // A handle outside the admitted window.
        assert_eq!(
            exact_background_text_target(Some(EDIT), OWNER, |_| false, |_| false),
            None
        );
    }
}

/// `None` when the focused element is no document this can append to.
async fn type_into_focused_document(
    hwnd: u64,
    expected_pid: Option<u32>,
    mode: ActualDelivery,
    text: &str,
) -> Result<Option<DeliveryOutcome>, Refusal> {
    if crate::input::is_chromium_target_window(hwnd) {
        return Ok(None);
    }
    let text = text.to_owned();
    let typed = spawn_blocking(move || try_type_focused_document_append(hwnd, expected_pid, &text));
    let unknown = FocusedDocumentTypeOutcome::Unknown("focused UIA task failed");
    focused_document_typed(typed.await.unwrap_or(unknown), mode)
}

fn focused_document_typed(
    outcome: FocusedDocumentTypeOutcome,
    mode: ActualDelivery,
) -> Result<Option<DeliveryOutcome>, Refusal> {
    let written = |verified| value_written(verified, mode).by("UIA ValuePattern");
    Ok(Some(match outcome {
        FocusedDocumentTypeOutcome::NotApplicable => return Ok(None),
        FocusedDocumentTypeOutcome::Unanswered => {
            let detail = "The target did not answer UI Automation in time".into();
            return Err(silent("type_text", Silent::Read { detail }));
        }
        FocusedDocumentTypeOutcome::Confirmed => written(true),
        FocusedDocumentTypeOutcome::Unknown(stage) => {
            written(false).detail(format!("the document may hold the text: {stage}"))
        }
    }))
}

#[cfg(test)]
mod value_written_tests {
    use super::*;
    use cua_driver_contract::{ActionEffect, ActionRoute};

    #[test]
    fn focused_document_results_are_accessibility_with_truthful_effects() {
        let typed = |outcome| focused_document_typed(outcome, ActualDelivery::NotApplicable);
        for (outcome, effect) in [
            (
                FocusedDocumentTypeOutcome::Confirmed,
                ActionEffect::Confirmed,
            ),
            (
                FocusedDocumentTypeOutcome::Unknown("value read-back failed"),
                ActionEffect::Unverifiable,
            ),
        ] {
            let typed = typed(outcome).unwrap().expect("the document took it");
            let public = typed.record.public_result().unwrap();
            assert_eq!(public.route, ActionRoute::Accessibility);
            assert_eq!(public.effect, effect);
            assert!(public.escalation.is_none());
        }
        assert!(typed(FocusedDocumentTypeOutcome::NotApplicable)
            .unwrap()
            .is_none());
        assert!(typed(FocusedDocumentTypeOutcome::Unanswered).is_err());
    }
}

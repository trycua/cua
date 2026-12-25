// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Target-bound input on KWin.
//!
//! KWin delivers libei input to whatever holds focus when it processes each
//! event, so activating a window and then sending input leaves a window in
//! which focus can move and the input lands elsewhere. The KWin helper's input
//! gate (protocol 2, [`super::kwin_helper::InputGate`]) closes it: while armed,
//! an input filter inside KWin lets this process's libei events reach only the
//! target window or its transients, and holds back any event that would reach
//! another window. KWin decides per event, after resolving focus and before any
//! window sees the event, so no check-then-send gap remains.
//!
//! [`gated`] arms the gate around a body of input, and a KWin window is
//! activated for input only inside it ([`activate_for_input`]), so every KWin
//! input route is bound to its target or refused. While a gate is armed the
//! non-libei routes (wlroots virtual pointer and keyboard, `wtype`) stand down
//! because the gate sees only libei devices.

use crate::input::Request;
use std::cell::{Cell, OnceCell};
use std::time::{Duration, Instant};

use crate::kwin_input_ready::{
    classify_gate_verdict, ensure_client_ready, format_client_readiness_error,
    format_gate_verdict_error, gate_settled, ClientFocus, CompositorFocus, GateDrain,
    GateExpectation, ReadinessHost, CLIENT_FOCUS_CONFIRM, CLIENT_PROBE_STEP_TIMEOUT,
    COMPOSITOR_FOCUS_CONFIRM, FOCUS_POLL_INTERVAL, GATE_DRAIN_WAIT,
};

use super::{kwin_capture, kwin_helper};

/// Live only for the body of one compositor gate. A nested call may
/// borrow this state for the same window. Nothing survives disarming.
pub(crate) struct Gate {
    window_id: u64,
    handle: Option<kwin_helper::GateHandle>,
    focus_target: OnceCell<String>,
    freshly_activated: Cell<bool>,
    presses: Cell<GateExpectation>,
}

impl Gate {
    fn new(window_id: u64, handle: Option<kwin_helper::GateHandle>) -> Self {
        Self {
            window_id,
            handle,
            focus_target: OnceCell::new(),
            freshly_activated: Cell::new(false),
            presses: Cell::default(),
        }
    }

    fn for_window(req: Request<'_>, id: u64) -> Option<&Self> {
        req.gate.filter(|gate| gate.window_id == id)
    }

    fn focus(&self) -> Option<(&kwin_helper::GateHandle, &str)> {
        Some((self.handle.as_ref()?, self.focus_target.get()?))
    }

    fn mark_drained(&self, up_to: u64) {
        let mut presses = self.presses.get();
        presses.mark_drain_attempted(up_to);
        self.presses.set(presses);
    }
}

/// Earlier pointer events on the same gate cannot count as key presses.
#[cfg(feature = "portal-input")]
pub(crate) fn passed_baseline(req: Request<'_>) -> Option<u64> {
    let handle = req.gate?.handle.as_ref()?;
    let timeout = req
        .deadline(CLIENT_PROBE_STEP_TIMEOUT)
        .saturating_duration_since(Instant::now());
    handle.counts(timeout).ok().map(|counts| counts.passed)
}

#[cfg(feature = "portal-input")]
pub(crate) fn note_expected_key_presses(req: Request<'_>, baseline: Option<u64>, count: u64) {
    if let Some(gate) = req.gate {
        let mut presses = gate.presses.get();
        presses.record_presses(baseline, count);
        gate.presses.set(presses);
    }
}

/// Whether KWin can bind input to `window_id`: the helper's input gate is
/// loaded and the window is a KWin handle.
pub(crate) fn ready(window_id: u64) -> bool {
    bindable(window_id, kwin_helper::available())
}

/// Whether `window_id` is a KWin handle and `gate_loaded` says the helper's
/// input gate is there to bind input to it.
pub(crate) fn bindable(window_id: u64, gate_loaded: bool) -> bool {
    gate_loaded && kwin_capture::uuid_for(window_id).is_some()
}

/// The refusal for a KWin window when the input gate is missing.
pub(crate) fn unavailable(window_id: u64) -> anyhow::Error {
    anyhow::anyhow!(
        "foreground_unavailable: KWin input can be bound to window {window_id} only through \
         the Cua KWin helper's input gate (kwin-target-helper protocol {}), which is not \
         loaded; run `cua-driver kwin-capture on` to load it, or `cua-driver kwin-capture \
         status` to see what is missing; refusing global input because it could affect the \
         wrong application",
        kwin_helper::GATE_PROTOCOL_VERSION
    )
}

/// Run `body` with KWin holding back any of this process's libei input that
/// would reach a window other than `window_id`. Fails when the gate held any
/// event back or did not observe all sent keyboard presses passing through,
/// even if `body` succeeded, since then not all of its input landed. A gate
/// already borrowed by this request for the same window is reused.
pub(crate) fn gated<T>(
    req: Request<'_>,
    window_id: u64,
    body: impl FnOnce(Request<'_>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    match req.gate.map(|gate| gate.window_id) {
        Some(armed) if armed == window_id => return body(req),
        Some(armed) => anyhow::bail!(
            "foreground_unavailable: KWin input is already bound to window {armed}; \
             refusing input to window {window_id}"
        ),
        None => {}
    }
    let uuid = kwin_capture::uuid_for(window_id).ok_or_else(|| unavailable(window_id))?;
    let owner = kwin_helper::gate_owner().ok_or_else(|| unavailable(window_id))?;
    let client = libei_client()?;
    let gate = kwin_helper::InputGate::arm(&owner, &uuid, &client)
        .map_err(|error| error.context(unavailable(window_id)))?;
    let state = Gate::new(window_id, gate.handle());
    let result = body(Request {
        gate: Some(&state),
        ..req
    });
    let presses = state.presses.get();
    let expected_presses = presses.expected;
    let undrained = presses.undrained();
    let counts = if result.is_ok() && undrained > 0 {
        let drain_budget = req
            .deadline(GATE_DRAIN_WAIT)
            .saturating_duration_since(Instant::now());
        gate.disarm_after(expected_presses, drain_budget)
    } else {
        gate.disarm()
    };
    verdict_with_expected(window_id, result, expected_presses, counts)
}

/// Activate `window_id` and confirm KWin moved both activation and keyboard
/// focus to it. Only inside [`gated`] for the same window: outside it, focus
/// could move again before input lands, and the input would reach another
/// window.
pub(crate) fn activate_for_input(
    req: Request<'_>,
    window_id: u64,
    pid: Option<u32>,
) -> anyhow::Result<()> {
    let state = Gate::for_window(req, window_id).ok_or_else(|| unavailable(window_id))?;
    let handle = state
        .handle
        .as_ref()
        .ok_or_else(|| unavailable(window_id))?;
    let uuid = kwin_capture::uuid_for(window_id).ok_or_else(|| unavailable(window_id))?;
    // A menu may leave keyboard focus on its verified owner. This preflight
    // never changes the armed target: the compositor still checks each event
    // against the popup itself, so input cannot reach the parent or a sibling.
    let focus_target = kwin_capture::popup_owner(window_id).unwrap_or(uuid);
    anyhow::ensure!(
        state
            .focus_target
            .get()
            .is_none_or(|old| *old == focus_target),
        "foreground_unavailable: KWin popup changed owner during input"
    );
    let was_focused = handle
        .focus(&focus_target, CLIENT_PROBE_STEP_TIMEOUT)
        .is_ok_and(|focus| focus.into_compositor_focus().holds_keyboard());
    kwin_capture::activate(window_id, pid)?;
    let deadline = req.deadline(COMPOSITOR_FOCUS_CONFIRM);
    let mut last_focus: Option<CompositorFocus> = None;
    let focused = cua_driver_core::desktop_state::foreground::confirm(deadline, |limit| {
        let step = limit
            .saturating_duration_since(Instant::now())
            .min(CLIENT_PROBE_STEP_TIMEOUT);
        if step.is_zero() {
            return Ok(false);
        }
        let focus = handle.focus(&focus_target, step)?.into_compositor_focus();
        last_focus = Some(focus);
        if !focus.known {
            anyhow::bail!(
                "foreground_unavailable: KWin window {window_id} closed before keyboard focus \
                 was confirmed; no input was sent"
            );
        }
        Ok(focus.holds_keyboard())
    })?;
    anyhow::ensure!(
        focused,
        "foreground_unavailable: KWin reported window {window_id} active, but did not confirm \
         active keyboard focus (known={}, keyboard={}, active={}); no input was sent",
        last_focus.is_some_and(|focus| focus.known),
        last_focus.is_some_and(|focus| focus.keyboard),
        match last_focus.and_then(|focus| focus.active) {
            Some(true) => "true",
            Some(false) => "false",
            None => "unknown",
        },
    );
    state.focus_target.get_or_init(|| focus_target);
    if !was_focused {
        state.freshly_activated.set(true);
    }
    Ok(())
}

/// Wait for a freshly activated KWin window's client to acknowledge focus via
/// AT-SPI while KWin continues holding active keyboard focus on it.
///
/// When the window was already active or `frame` is `None` (no AT-SPI or no
/// uniquely matched frame), returns `Ok(())` without sleeping.
pub(crate) fn confirm_keyboard_ready(
    req: Request<'_>,
    window_id: u64,
    frame: Option<&crate::atspi::native::ObjectRef>,
) -> anyhow::Result<()> {
    let gate = Gate::for_window(req, window_id).ok_or_else(|| unavailable(window_id))?;
    let (handle, focus_target) = gate.focus().ok_or_else(|| unavailable(window_id))?;
    let Some(frame) = frame else {
        return Ok(());
    };
    let deadline = req.deadline(CLIENT_FOCUS_CONFIRM);
    let mut host = KwinReadinessHost {
        req,
        handle,
        focus_target,
        frame,
        deadline,
    };
    match ensure_client_ready(&mut host, !gate.freshly_activated.get()) {
        Ok(_) => {
            gate.freshly_activated.set(false);
            Ok(())
        }
        Err(error) => Err(anyhow::anyhow!(
            "{}",
            format_client_readiness_error(window_id, &error)
        )),
    }
}

/// Verify KWin still holds active keyboard focus on `window_id` immediately
/// before emitting keyboard input, failing closed before any key is sent.
pub(crate) fn ensure_still_focused(req: Request<'_>, window_id: u64) -> anyhow::Result<()> {
    let Some((handle, focus_target)) = Gate::for_window(req, window_id).and_then(Gate::focus)
    else {
        return Err(unavailable(window_id));
    };
    let timeout = req
        .deadline(COMPOSITOR_FOCUS_CONFIRM)
        .saturating_duration_since(Instant::now())
        .min(CLIENT_PROBE_STEP_TIMEOUT);
    let focus = handle
        .focus(focus_target, timeout)
        .map_err(|error| {
            anyhow::anyhow!(
                "foreground_unavailable: KWin could not confirm focus on window {window_id} \
                 before input was sent ({error:#}); no input was sent"
            )
        })?
        .into_compositor_focus();
    if !focus.known {
        anyhow::bail!(
            "foreground_unavailable: KWin window {window_id} closed before input was sent; no \
             input was sent"
        );
    }
    if !focus.holds_keyboard() {
        anyhow::bail!(
            "foreground_unavailable: focus left KWin window {window_id} before input was sent; \
             no input was sent"
        );
    }
    Ok(())
}

/// Whether KWin still holds active keyboard focus on `window_id`. Fails closed
/// (`false`) when the gate is absent, the window closed, focus moved, or the
/// helper does not answer within `timeout`.
pub(crate) fn holds_focus_for(req: Request<'_>, window_id: u64, timeout: Duration) -> bool {
    let Some((handle, focus_target)) = Gate::for_window(req, window_id).and_then(Gate::focus)
    else {
        return false;
    };
    handle
        .focus(focus_target, timeout)
        .is_ok_and(|focus| focus.into_compositor_focus().holds_keyboard())
}

/// Poll `GetInputGate` while the gate is still armed until every expected
/// keyboard press has been observed, a drop occurred, or [`GATE_DRAIN_WAIT`]
/// elapses.
///
/// Marks the expected count as drain-attempted on every outcome (including
/// [`GateDrain::Incomplete`]) so [`gated`] does not poll `GetInputGate` for a
/// second full [`GATE_DRAIN_WAIT`] when disarming the same batch.
pub(crate) fn drain_expected_input(req: Request<'_>, window_id: u64) -> GateDrain {
    let Some(gate) = Gate::for_window(req, window_id) else {
        return GateDrain::Ready;
    };
    let expected = gate.presses.get().expected;
    if expected == 0 {
        return GateDrain::Ready;
    }
    let Some(handle) = &gate.handle else {
        gate.mark_drained(expected);
        return GateDrain::Incomplete;
    };
    let deadline = req.deadline(GATE_DRAIN_WAIT);
    drain_expected_input_with(
        gate,
        expected,
        || deadline.saturating_duration_since(Instant::now()),
        |step| handle.counts(step),
        std::thread::sleep,
    )
}

fn drain_expected_input_with(
    gate: &Gate,
    expected: u64,
    mut remaining: impl FnMut() -> Duration,
    mut poll: impl FnMut(Duration) -> anyhow::Result<kwin_helper::GateCounts>,
    mut sleep: impl FnMut(Duration),
) -> GateDrain {
    let outcome = loop {
        let rem = remaining();
        if rem.is_zero() {
            break GateDrain::Incomplete;
        }
        let step = rem.min(CLIENT_PROBE_STEP_TIMEOUT);
        match poll(step) {
            Ok(counts) if gate_settled(counts.passed, counts.dropped, expected) => {
                break if counts.dropped > 0 {
                    GateDrain::Dropped
                } else {
                    GateDrain::Ready
                };
            }
            Ok(_) => {}
            Err(_) => break GateDrain::Incomplete,
        }
        let rem = remaining();
        if rem.is_zero() {
            break GateDrain::Incomplete;
        }
        sleep(FOCUS_POLL_INTERVAL.min(rem));
    };
    gate.mark_drained(expected);
    outcome
}

struct KwinReadinessHost<'a> {
    req: Request<'a>,
    handle: &'a kwin_helper::GateHandle,
    focus_target: &'a str,
    frame: &'a crate::atspi::native::ObjectRef,
    deadline: Instant,
}

impl ReadinessHost for KwinReadinessHost<'_> {
    fn remaining(&mut self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    fn outer_remaining(&mut self) -> Duration {
        self.req
            .deadline(CLIENT_PROBE_STEP_TIMEOUT)
            .saturating_duration_since(Instant::now())
    }

    fn compositor_focus(&mut self, timeout: Duration) -> Result<CompositorFocus, String> {
        let bounded = self
            .req
            .deadline(timeout.min(CLIENT_PROBE_STEP_TIMEOUT))
            .saturating_duration_since(Instant::now());
        self.handle
            .focus(self.focus_target, bounded)
            .map(kwin_helper::Focus::into_compositor_focus)
            .map_err(|error| format!("{error:#}"))
    }

    fn client_focus(&mut self, timeout: Duration) -> ClientFocus {
        crate::atspi::probe_kwin_frame_focus(self.frame, timeout)
    }

    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// The handle of KWin's active window, to give focus back to afterwards.
pub(crate) fn active_window() -> anyhow::Result<Option<u64>> {
    let owner = kwin_helper::gate_owner()
        .ok_or_else(|| anyhow::anyhow!("the Cua KWin helper's input gate is not loaded"))?;
    Ok(kwin_helper::active_uuid(&owner)?.and_then(|uuid| kwin_capture::known_id_for(&uuid)))
}

/// The gate counts only devices KWin created for this process's libei client,
/// so the client must be connected before the gate is armed.
#[cfg(feature = "portal-input")]
fn libei_client() -> anyhow::Result<String> {
    super::libei::wait_keyboard_ready()?;
    Ok(super::libei::client_name())
}

#[cfg(not(feature = "portal-input"))]
fn libei_client() -> anyhow::Result<String> {
    anyhow::bail!(
        "foreground_unavailable: this build has no libei input, the only input KWin can bind \
         to one window"
    )
}

/// The outcome of a gated body: its own result, unless the gate held input
/// back, missed sent keyboard presses, or could not say what it did.
fn verdict_with_expected<T>(
    window_id: u64,
    result: anyhow::Result<T>,
    expected_presses: u64,
    counts: anyhow::Result<kwin_helper::GateCounts>,
) -> anyhow::Result<T> {
    let mapped = counts
        .map(|counts| (counts.passed, counts.dropped))
        .map_err(|error| format!("{error:#}"));
    let Some(failure) = classify_gate_verdict(result.is_ok(), expected_presses, mapped) else {
        return result;
    };
    let held_back = anyhow::anyhow!("{}", format_gate_verdict_error(window_id, &failure));
    match result {
        Ok(_) => Err(held_back),
        Err(error) => {
            let note = format!("{error:#}; {held_back}");
            Err(error.context(note))
        }
    }
}

#[cfg(test)]
fn verdict<T>(
    window_id: u64,
    result: anyhow::Result<T>,
    counts: anyhow::Result<kwin_helper::GateCounts>,
) -> anyhow::Result<T> {
    verdict_with_expected(window_id, result, 0, counts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kwin_helper::GateCounts;

    fn counts(passed: u64, dropped: u64) -> anyhow::Result<GateCounts> {
        Ok(GateCounts { passed, dropped })
    }

    #[test]
    fn input_that_all_reached_the_target_keeps_the_body_result() {
        assert_eq!(verdict(7, Ok("sent"), counts(4, 0)).unwrap(), "sent");
        assert_eq!(
            verdict_with_expected(7, Ok("sent"), 4, counts(4, 0)).unwrap(),
            "sent"
        );
        let error = verdict::<()>(7, Err(anyhow::anyhow!("body failed")), counts(1, 0));
        assert_eq!(error.unwrap_err().to_string(), "body failed");
    }

    #[test]
    fn missing_expected_key_presses_fail_as_unverified_only_when_body_succeeded() {
        let short = verdict_with_expected(7, Ok("sent"), 4, counts(0, 0)).unwrap_err();
        assert!(
            short
                .to_string()
                .starts_with("input_unverified: KWin's input gate for window 7 recorded only 0"),
            "{short}"
        );
        let failed_body = verdict_with_expected::<()>(
            7,
            Err(anyhow::anyhow!("refused before send")),
            4,
            counts(0, 0),
        )
        .unwrap_err();
        assert_eq!(failed_body.to_string(), "refused before send");
    }

    #[test]
    fn held_back_input_fails_the_call_even_when_the_body_succeeded() {
        let error = verdict(7, Ok("sent"), counts(1, 2)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "input_interrupted: focus left window 7 while its input was sent; KWin held back \
             2 event(s), which reached no other window, after 1 reached window 7"
        );
    }

    #[test]
    fn a_gate_that_cannot_report_fails_the_call() {
        let error = verdict(7, Ok(()), Err(anyhow::anyhow!("no reply"))).unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("input_unverified: KWin's input gate for window 7"),
            "{error}"
        );
    }

    #[test]
    fn a_failed_body_keeps_its_error_and_names_the_held_back_input() {
        let error =
            verdict::<()>(7, Err(anyhow::anyhow!("libei closed")), counts(0, 3)).unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("libei closed"), "{text}");
        assert!(text.contains("KWin held back 3 event(s)"), "{text}");
    }

    #[test]
    fn only_the_request_that_borrows_a_gate_can_reuse_it_for_the_same_window() {
        let gate = Gate::new(1, None);
        let req = Request {
            gate: Some(&gate),
            ..Request::default()
        };
        let other = Request::default();
        for request in [req, other] {
            let error = activate_for_input(request, 2, None).unwrap_err();
            assert!(error
                .to_string()
                .starts_with("foreground_unavailable: KWin input can be bound"));
        }
        let error =
            gated(req, 2, |_| -> anyhow::Result<()> { panic!("wrong window") }).unwrap_err();
        assert!(error.to_string().contains("already bound to window 1"));
        gated(req, 1, |nested| {
            assert!(std::ptr::eq(nested.gate.unwrap(), &gate));
            assert!(other.gate.is_none());
            Ok(())
        })
        .unwrap();
        assert!(!holds_focus_for(other, 1, Duration::from_millis(10)));
        assert_eq!(drain_expected_input(other, 1), GateDrain::Ready);
    }

    #[cfg(feature = "portal-input")]
    #[test]
    fn key_counts_follow_the_request_even_when_windows_match() {
        let a = Gate::new(10, None);
        let b = Gate::new(10, None);
        let first = Request {
            gate: Some(&a),
            ..Request::default()
        };
        let second = Request {
            gate: Some(&b),
            ..Request::default()
        };
        note_expected_key_presses(first, Some(2), 4);
        note_expected_key_presses(second, None, 2);
        assert_eq!(a.presses.get().expected, 6);
        note_expected_key_presses(first, Some(5), 1);
        note_expected_key_presses(second, None, 3);
        assert_eq!(a.presses.get().expected, 7);
        assert_eq!(b.presses.get().expected, 5);
    }

    #[test]
    fn incomplete_drain_marks_presses_attempted_to_avoid_double_drain() {
        let gate = Gate::new(11, None);
        gate.presses.set(GateExpectation {
            expected: 4,
            ..Default::default()
        });
        let rem = std::cell::Cell::new(Duration::from_millis(25));
        let mut polls = 0usize;
        let outcome = drain_expected_input_with(
            &gate,
            4,
            || rem.get(),
            |_step| {
                polls += 1;
                rem.set(rem.get().saturating_sub(Duration::from_millis(5)));
                Ok(GateCounts {
                    passed: 1,
                    dropped: 0,
                })
            },
            |d| rem.set(rem.get().saturating_sub(d)),
        );
        assert_eq!(outcome, GateDrain::Incomplete);
        assert_eq!(polls, 2);
        let undrained = gate.presses.get().undrained();
        assert_eq!(undrained, 0);

        // New presses in the same gate remain undrained, and an error drain also marks them.
        gate.presses.set(GateExpectation {
            expected: 6,
            ..gate.presses.get()
        });
        assert_eq!(gate.presses.get().undrained(), 2);
        let err_outcome = drain_expected_input_with(
            &gate,
            6,
            || Duration::from_millis(100),
            |_step| Err(anyhow::anyhow!("bus closed")),
            |_d| panic!("error drain must not sleep"),
        );
        assert_eq!(err_outcome, GateDrain::Incomplete);
        assert_eq!(gate.presses.get().undrained(), 0);
    }
}

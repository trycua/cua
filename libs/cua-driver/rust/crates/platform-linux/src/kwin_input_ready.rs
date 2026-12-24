// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure KWin Wayland foreground keyboard readiness, gate-drain verdict, and
//! focus-guarded read-back state machines.
//!
//! Confirming `org_kde_plasma_window` `Active` and KWin's `GetFocus`
//! (`focusedKeyboardSurface`) only proves the compositor updated its own seat
//! state. On a freshly activated window, the client may not yet have processed
//! `wl_keyboard.enter` / `xdg_toplevel.configure(activated)` when `libei` key
//! events arrive, and restoring the prior window immediately after
//! `ei_connection.sync` can revoke focus before the client (or an active input
//! method) commits those keys.
//!
//! Kept free of D-Bus, Wayland, AT-SPI, and EIS I/O so every transition,
//! timeout boundary, and verdict message is unit-tested on every host.

use std::time::Duration;

use crate::type_text_readback::{classify_readback, ReadbackValue, ReadbackVerdict};

/// Maximum time KWin may take to report `known && keyboard && active != Some(false)`
/// after activation succeeds.
pub(crate) const COMPOSITOR_FOCUS_CONFIRM: Duration = Duration::from_millis(500);

/// Maximum time to resolve the target window's unique AT-SPI top-level frame
/// before activation (also ensures the shared focus tracker is subscribed).
pub(crate) const FRAME_RESOLVE_BUDGET: Duration = Duration::from_millis(300);

/// Maximum time a freshly activated client gets to report `Active` on its
/// uniquely matched AT-SPI frame (or `Focused` on a descendant inside it).
pub(crate) const CLIENT_FOCUS_CONFIRM: Duration = Duration::from_millis(500);

/// Per-probe timeout for a single AT-SPI state check during readiness polling.
pub(crate) const CLIENT_PROBE_STEP_TIMEOUT: Duration = Duration::from_millis(100);

/// Maximum time to snapshot the focused editable's pre-type text inside a KWin
/// frame.
pub(crate) const FOCUS_SNAPSHOT_BUDGET: Duration = Duration::from_millis(150);

/// Interval between consecutive focus/gate probes while waiting for readiness
/// or drain.
pub(crate) const FOCUS_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Maximum time to wait for KWin's input gate (`GetInputGate`) to observe all
/// sent key presses after `libei` acknowledges them.
pub(crate) const GATE_DRAIN_WAIT: Duration = Duration::from_millis(250);

/// Maximum time to keep a KWin window focused while polling AT-SPI read-back
/// after sending key events. A confirming read returns on the first tick with
/// no sleep; holding focus until the text lands prevents restoring the prior
/// window from racing in-flight client or input-method processing.
pub(crate) const KEY_READBACK_BUDGET: Duration = Duration::from_millis(500);

/// Interval between consecutive AT-SPI read-back probes after KWin typing.
pub(crate) const KEY_READBACK_INTERVAL: Duration = Duration::from_millis(25);

/// Bounded single-turn client D-Bus sync timeout before restoring focus when
/// no readable editable was captured for read-back.
pub(crate) const POST_SEND_SYNC_TIMEOUT: Duration = Duration::from_millis(100);

/// Compositor-side focus state reported by `org.cua.KWinTarget.GetFocus`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct CompositorFocus {
    pub known: bool,
    pub keyboard: bool,
    /// `None` when an older compiled protocol-2 `cua_kwin_target_helper.so`
    /// omits `"active"`. Treated as compatible because `kwin_capture::activate`
    /// already confirmed `org_kde_plasma_window` `Active`.
    pub active: Option<bool>,
}

impl CompositorFocus {
    /// Whether KWin still knows the target window and currently routes
    /// keyboard focus to it (or a transient child) without reporting it
    /// inactive.
    ///
    /// Fails closed when `active == Some(false)` and accepts `Some(true)` or
    /// `None` (legacy protocol-2 helper).
    pub(crate) fn holds_keyboard(self) -> bool {
        self.known && self.keyboard && self.active != Some(false)
    }
}

/// Client-side AT-SPI focus acknowledgement for a uniquely matched KWin frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ClientFocus {
    /// The matched frame reports `Active` (or `Focused`), or a verified
    /// descendant inside it reports `Focused`.
    Ready,
    /// The matched frame answered `GetState`, but neither it nor any verified
    /// descendant reports active/focused yet.
    Pending,
    /// The client did not answer the AT-SPI probe within the step timeout.
    Unresponsive,
    /// AT-SPI is unavailable, the process is unregistered, or no unique frame
    /// matched the window (for example a popup, `NO_AT_BRIDGE=1`, or duplicate
    /// window titles).
    Unavailable,
}

/// Successful outcome of [`ensure_client_ready`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ClientReadiness {
    /// The target was already active and keyboard-focused before this call.
    AlreadyActive,
    /// The client acknowledged the fresh activation while KWin still held
    /// focus on the target.
    Confirmed,
    /// The client answered AT-SPI `GetState` promptly across the readiness
    /// budget without setting `Active` or exposing a `Focused` descendant (for
    /// example QtQuick, AccessKit, Java Swing, or a canvas), and KWin still
    /// held active keyboard focus on the final recheck.
    ResponsiveUnconfirmed,
    /// Client-side AT-SPI observation was unavailable; KWin compositor focus
    /// and the input gate remain the sole focus witnesses.
    Unavailable,
}

/// Why a freshly activated KWin window was refused before sending keys.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ClientReadinessError {
    WindowGone,
    FocusLost,
    Unresponsive { elapsed: Duration },
    CompositorError(String),
    DeadlineElapsed,
}

/// Platform operations driven by [`ensure_client_ready`].
pub(crate) trait ReadinessHost {
    /// Remaining budget for the bounded client-readiness wait itself.
    fn remaining(&mut self) -> Duration;
    /// Remaining budget of the enclosing call, used to bound single
    /// `compositor_focus` steps when the readiness slice has only 0–2 ms left.
    fn outer_remaining(&mut self) -> Duration;
    fn compositor_focus(&mut self, timeout: Duration) -> Result<CompositorFocus, String>;
    fn client_focus(&mut self, timeout: Duration) -> ClientFocus;
    fn sleep(&mut self, duration: Duration);
}

fn recheck_compositor_focus(host: &mut impl ReadinessHost) -> Result<(), ClientReadinessError> {
    let timeout = CLIENT_PROBE_STEP_TIMEOUT.min(host.outer_remaining());
    if timeout.is_zero() {
        return Err(ClientReadinessError::DeadlineElapsed);
    }
    let focus = host
        .compositor_focus(timeout)
        .map_err(ClientReadinessError::CompositorError)?;
    if !focus.known {
        return Err(ClientReadinessError::WindowGone);
    }
    if !focus.holds_keyboard() {
        return Err(ClientReadinessError::FocusLost);
    }
    Ok(())
}

/// Confirm that a freshly activated KWin window's client has acknowledged the
/// focus transition before keyboard events are emitted.
///
/// Re-checks KWin compositor focus on every poll and once more after the client
/// reports [`ClientFocus::Ready`]. Already-active windows return immediately.
/// Never sleeps after [`ClientFocus::Ready`], [`ClientFocus::Unavailable`], or
/// any error.
///
/// If the readiness wait expires while the client is still answering AT-SPI
/// `GetState` promptly ([`ClientFocus::Pending`]) and the enclosing call budget
/// remains, performs a final compositor recheck and returns
/// [`ClientReadiness::ResponsiveUnconfirmed`] so healthy toolkits that never
/// set `State::Active` on their top-level frame are not falsely refused, while
/// `Unresponsive`, `FocusLost`, `WindowGone`, `CompositorError`, and
/// `DeadlineElapsed` still fail closed.
pub(crate) fn ensure_client_ready(
    host: &mut impl ReadinessHost,
    already_active: bool,
) -> Result<ClientReadiness, ClientReadinessError> {
    if already_active {
        return Ok(ClientReadiness::AlreadyActive);
    }
    let initial = host.remaining();
    let mut last_client: Option<ClientFocus> = None;
    let mut compositor_confirmed = false;

    while !host.remaining().is_zero() {
        recheck_compositor_focus(host)?;
        compositor_confirmed = true;

        let rem = host.remaining();
        if rem.is_zero() {
            break;
        }
        let step = rem.min(CLIENT_PROBE_STEP_TIMEOUT);
        compositor_confirmed = false;
        match host.client_focus(step) {
            ClientFocus::Ready => {
                recheck_compositor_focus(host)?;
                return Ok(ClientReadiness::Confirmed);
            }
            ClientFocus::Unavailable => return Ok(ClientReadiness::Unavailable),
            state @ (ClientFocus::Pending | ClientFocus::Unresponsive) => {
                last_client = Some(state);
            }
        }

        let rem = host.remaining();
        if rem.is_zero() {
            break;
        }
        host.sleep(FOCUS_POLL_INTERVAL.min(rem));
    }

    let elapsed = initial.saturating_sub(host.remaining());
    match last_client {
        Some(ClientFocus::Unresponsive) => Err(ClientReadinessError::Unresponsive { elapsed }),
        Some(ClientFocus::Pending) => {
            if compositor_confirmed {
                if host.outer_remaining().is_zero() {
                    return Err(ClientReadinessError::DeadlineElapsed);
                }
            } else {
                recheck_compositor_focus(host)?;
            }
            Ok(ClientReadiness::ResponsiveUnconfirmed)
        }
        _ => Err(ClientReadinessError::DeadlineElapsed),
    }
}

/// Format a `foreground_unavailable` error when [`ensure_client_ready`] refuses
/// a KWin window before any input is sent.
pub(crate) fn format_client_readiness_error(
    window_id: u64,
    error: &ClientReadinessError,
) -> String {
    match error {
        ClientReadinessError::WindowGone => format!(
            "foreground_unavailable: KWin window {window_id} closed while waiting for keyboard \
             focus readiness; no input was sent"
        ),
        ClientReadinessError::FocusLost => format!(
            "foreground_unavailable: focus left KWin window {window_id} while waiting for the \
             client to process activation; no input was sent"
        ),
        ClientReadinessError::Unresponsive { elapsed } => format!(
            "foreground_unavailable: KWin reported window {window_id} active and \
             keyboard-focused, but the client did not answer AT-SPI within {elapsed:?} to \
             confirm focus readiness; no input was sent"
        ),
        ClientReadinessError::CompositorError(detail) => format!(
            "foreground_unavailable: KWin could not confirm focus on window {window_id} while \
             waiting for client readiness ({detail}); no input was sent"
        ),
        ClientReadinessError::DeadlineElapsed => format!(
            "foreground_unavailable: the activation deadline elapsed before KWin window \
             {window_id} confirmed keyboard focus readiness; no input was sent"
        ),
    }
}

/// Tracks expected `passed` gate counts and how far draining has already been
/// attempted on an armed KWin input gate.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct GateExpectation {
    pub expected: u64,
    pub drain_attempted_up_to: u64,
}

impl GateExpectation {
    /// Record `added` newly emitted keyboard presses after an optional
    /// `baseline_passed` snapshot taken right before keyboard emission.
    ///
    /// Taking `max(self.expected, baseline_passed)` ensures prior pointer
    /// events in the same gated scope cannot mask a missing key press, while
    /// still accounting for in-flight presses from an earlier keyboard batch.
    #[cfg_attr(not(feature = "portal-input"), allow(dead_code))]
    pub(crate) fn record_presses(&mut self, baseline_passed: Option<u64>, added: u64) {
        if added == 0 {
            return;
        }
        let base = baseline_passed.map_or(self.expected, |passed| self.expected.max(passed));
        self.expected = base.saturating_add(added);
    }

    /// Record that a drain attempt covered up to `up_to` expected presses
    /// (whether it settled, observed a drop, or expired incomplete), avoiding a
    /// redundant second drain when disarming the same batch.
    pub(crate) fn mark_drain_attempted(&mut self, up_to: u64) {
        self.drain_attempted_up_to = self.drain_attempted_up_to.max(up_to.min(self.expected));
    }

    /// Number of expected presses recorded since the last drain attempt.
    pub(crate) fn undrained(self) -> u64 {
        self.expected.saturating_sub(self.drain_attempted_up_to)
    }
}

/// Whether KWin's input gate has observed enough events to stop draining:
/// either at least one event was held back, or `passed + dropped >= expected`.
pub(crate) fn gate_settled(passed: u64, dropped: u64, expected: u64) -> bool {
    dropped > 0 || passed.saturating_add(dropped) >= expected
}

/// Outcome of polling `GetInputGate` for sent keyboard presses while the gate
/// is still armed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum GateDrain {
    /// Every expected press passed through to the target with zero drops.
    Ready,
    /// At least one event was held back; `disarm` will fail with
    /// `input_interrupted`.
    Dropped,
    /// The gate did not observe all expected presses before the drain budget
    /// expired (or could not be queried); `disarm` will produce the final
    /// `input_unverified` / `input_interrupted` verdict.
    Incomplete,
}

/// Failure derived from KWin input-gate counts when disarming.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum GateVerdictError {
    Interrupted { passed: u64, dropped: u64 },
    Short { passed: u64, expected: u64 },
    Unreported(String),
}

/// Evaluate KWin's input-gate counts after a gated body completes.
///
/// Any held-back event fails the call (even when the body succeeded). When the
/// body succeeded with zero drops, every expected keyboard press sent during
/// the gate must also have been observed passing through to the target.
pub(crate) fn classify_gate_verdict(
    body_ok: bool,
    expected_presses: u64,
    counts: Result<(u64, u64), String>,
) -> Option<GateVerdictError> {
    match counts {
        Ok((passed, dropped)) if dropped > 0 => {
            Some(GateVerdictError::Interrupted { passed, dropped })
        }
        Ok((passed, 0)) if body_ok && passed < expected_presses => Some(GateVerdictError::Short {
            passed,
            expected: expected_presses,
        }),
        Ok(_) => None,
        Err(detail) => Some(GateVerdictError::Unreported(detail)),
    }
}

/// Format a [`GateVerdictError`] using the driver's established KWin gate
/// error prefixes (`input_interrupted` / `input_unverified`).
pub(crate) fn format_gate_verdict_error(window_id: u64, error: &GateVerdictError) -> String {
    match error {
        GateVerdictError::Interrupted { passed, dropped } => format!(
            "input_interrupted: focus left window {window_id} while its input was sent; \
             KWin held back {dropped} event(s), which reached no other window, after {passed} \
             reached window {window_id}"
        ),
        GateVerdictError::Short { passed, expected } => format!(
            "input_unverified: KWin's input gate for window {window_id} recorded only {passed} \
             passed event(s) (0 dropped) after {expected} key press(es) were sent; verify the \
             window before retrying"
        ),
        GateVerdictError::Unreported(detail) => format!(
            "input_unverified: KWin's input gate for window {window_id} did not report what \
             it let through ({detail}); any input it held back reached no other window"
        ),
    }
}

/// Whether `text` is safe to verify via post-keystroke AT-SPI text read-back.
///
/// Whitespace-only strings are never verified (matching AT-SPI read-back), and
/// strings containing line breaks or tabs are skipped because `Return` and
/// `Tab` can submit forms, move focus, or trigger editor auto-indentation,
/// which would turn valid key delivery into a false mismatch.
pub(crate) fn supports_key_readback(text: &str) -> bool {
    !text.trim().is_empty() && !text.chars().any(|ch| matches!(ch, '\n' | '\r' | '\t'))
}

/// Outcome of [`poll_readback_guarded`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GuardedReadback {
    pub verdict: ReadbackVerdict,
    pub focus_lost: bool,
}

/// Platform operations driven by [`poll_readback_guarded`].
pub(crate) trait ReadbackHost {
    fn remaining(&mut self) -> Duration;
    fn read(&mut self, timeout: Duration) -> ReadbackValue;
    fn still_focused(&mut self, timeout: Duration) -> bool;
    fn sleep(&mut self, duration: Duration);
}

/// Poll an AT-SPI editable until `text` appears, read-back becomes unavailable,
/// KWin focus leaves the target window, or the budget expires.
///
/// Reads before checking focus so text that already landed just as focus moved
/// away is still reported as [`ReadbackVerdict::Confirmed`]. Returns
/// immediately on confirmation, unavailability, or focus loss with no sleep.
pub(crate) fn poll_readback_guarded(
    text: &str,
    before: &ReadbackValue,
    host: &mut impl ReadbackHost,
) -> GuardedReadback {
    if !supports_key_readback(text) {
        return GuardedReadback {
            verdict: ReadbackVerdict::Unverifiable,
            focus_lost: false,
        };
    }
    loop {
        let rem = host.remaining();
        let after = host.read(rem.max(Duration::from_millis(1)));
        let unavailable = matches!(after, ReadbackValue::Unavailable);
        let verdict = classify_readback(text, before, after);
        if matches!(verdict, ReadbackVerdict::Confirmed { .. }) || unavailable {
            return GuardedReadback {
                verdict,
                focus_lost: false,
            };
        }
        let rem = host.remaining();
        if rem.is_zero() {
            return GuardedReadback {
                verdict,
                focus_lost: false,
            };
        }
        if !host.still_focused(rem.min(CLIENT_PROBE_STEP_TIMEOUT)) {
            return GuardedReadback {
                verdict,
                focus_lost: true,
            };
        }
        let rem = host.remaining();
        if rem.is_zero() {
            return GuardedReadback {
                verdict,
                focus_lost: false,
            };
        }
        host.sleep(KEY_READBACK_INTERVAL.min(rem));
    }
}

/// Error message when KWin focus left the target window after key presses were
/// sent and before the focused editable reflected them.
pub(crate) fn format_focus_lost_after_send(window_id: u64, text_len: usize) -> String {
    format!(
        "input_unverified: focus left KWin window {window_id} after sending {text_len} \
         character(s) before the focused editable reflected the typed text; confirm with \
         get_window_state before retrying"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    const HELD: CompositorFocus = CompositorFocus {
        known: true,
        keyboard: true,
        active: Some(true),
    };

    struct FakeReadinessHost {
        remaining: Duration,
        outer_remaining: Duration,
        compositor: VecDeque<(Result<CompositorFocus, String>, Duration)>,
        client: VecDeque<(ClientFocus, Duration)>,
        sleeps: Vec<Duration>,
        compositor_timeouts: Vec<Duration>,
        compositor_calls: usize,
        client_calls: usize,
    }

    impl FakeReadinessHost {
        fn new(remaining: Duration) -> Self {
            Self {
                remaining,
                outer_remaining: remaining,
                compositor: VecDeque::new(),
                client: VecDeque::new(),
                sleeps: Vec::new(),
                compositor_timeouts: Vec::new(),
                compositor_calls: 0,
                client_calls: 0,
            }
        }

        fn with_outer_remaining(mut self, outer_remaining: Duration) -> Self {
            self.outer_remaining = outer_remaining;
            self
        }

        fn consume(&mut self, elapsed: Duration) {
            self.remaining = self.remaining.saturating_sub(elapsed);
            self.outer_remaining = self.outer_remaining.saturating_sub(elapsed);
        }
    }

    impl ReadinessHost for FakeReadinessHost {
        fn remaining(&mut self) -> Duration {
            self.remaining
        }

        fn outer_remaining(&mut self) -> Duration {
            self.outer_remaining
        }

        fn compositor_focus(&mut self, timeout: Duration) -> Result<CompositorFocus, String> {
            self.compositor_calls += 1;
            self.compositor_timeouts.push(timeout);
            let (result, cost) = self
                .compositor
                .pop_front()
                .expect("unexpected compositor_focus call");
            self.consume(cost.min(timeout));
            result
        }

        fn client_focus(&mut self, timeout: Duration) -> ClientFocus {
            self.client_calls += 1;
            let (result, cost) = self
                .client
                .pop_front()
                .expect("unexpected client_focus call");
            self.consume(cost.min(timeout));
            result
        }

        fn sleep(&mut self, duration: Duration) {
            self.sleeps.push(duration);
            self.consume(duration);
        }
    }

    #[test]
    fn compositor_focus_requires_known_keyboard_and_non_false_active() {
        assert!(HELD.holds_keyboard());
        assert!(CompositorFocus {
            known: true,
            keyboard: true,
            active: None,
        }
        .holds_keyboard());
        for bad in [
            CompositorFocus {
                known: false,
                keyboard: true,
                active: Some(true),
            },
            CompositorFocus {
                known: false,
                keyboard: true,
                active: None,
            },
            CompositorFocus {
                known: true,
                keyboard: false,
                active: Some(true),
            },
            CompositorFocus {
                known: true,
                keyboard: false,
                active: None,
            },
            CompositorFocus {
                known: true,
                keyboard: true,
                active: Some(false),
            },
            CompositorFocus::default(),
        ] {
            assert!(!bad.holds_keyboard(), "{bad:?}");
        }
    }

    #[test]
    fn already_active_window_skips_client_readiness_polling() {
        let mut host = FakeReadinessHost::new(CLIENT_FOCUS_CONFIRM);
        assert_eq!(
            ensure_client_ready(&mut host, true),
            Ok(ClientReadiness::AlreadyActive)
        );
        assert_eq!(host.compositor_calls, 0);
        assert_eq!(host.client_calls, 0);
        assert!(host.sleeps.is_empty());
    }

    #[test]
    fn freshly_activated_window_waits_until_client_ready_and_rechecks_compositor() {
        let mut host = FakeReadinessHost::new(Duration::from_millis(200));
        host.compositor = VecDeque::from([
            (Ok(HELD), Duration::from_millis(1)),
            (Ok(HELD), Duration::from_millis(1)),
            (Ok(HELD), Duration::from_millis(1)),
        ]);
        host.client = VecDeque::from([
            (ClientFocus::Pending, Duration::from_millis(2)),
            (ClientFocus::Ready, Duration::from_millis(2)),
        ]);
        assert_eq!(
            ensure_client_ready(&mut host, false),
            Ok(ClientReadiness::Confirmed)
        );
        assert_eq!(host.client_calls, 2);
        assert_eq!(host.compositor_calls, 3);
        assert_eq!(host.sleeps, vec![FOCUS_POLL_INTERVAL]);
    }

    #[test]
    fn unavailable_atspi_returns_immediately_without_sleeping() {
        let mut host = FakeReadinessHost::new(CLIENT_FOCUS_CONFIRM);
        host.compositor = VecDeque::from([(Ok(HELD), Duration::from_millis(1))]);
        host.client = VecDeque::from([(ClientFocus::Unavailable, Duration::from_millis(1))]);
        assert_eq!(
            ensure_client_ready(&mut host, false),
            Ok(ClientReadiness::Unavailable)
        );
        assert_eq!(host.compositor_calls, 1);
        assert!(host.sleeps.is_empty());
    }

    #[test]
    fn focus_lost_or_window_gone_before_or_after_client_ready_refuses() {
        let mut lost_before = FakeReadinessHost::new(CLIENT_FOCUS_CONFIRM);
        lost_before.compositor = VecDeque::from([(
            Ok(CompositorFocus {
                known: true,
                keyboard: true,
                active: Some(false),
            }),
            Duration::from_millis(1),
        )]);
        assert_eq!(
            ensure_client_ready(&mut lost_before, false),
            Err(ClientReadinessError::FocusLost)
        );
        assert_eq!(lost_before.client_calls, 0);

        let mut gone = FakeReadinessHost::new(CLIENT_FOCUS_CONFIRM);
        gone.compositor = VecDeque::from([(
            Ok(CompositorFocus {
                known: false,
                keyboard: false,
                active: Some(false),
            }),
            Duration::from_millis(1),
        )]);
        assert_eq!(
            ensure_client_ready(&mut gone, false),
            Err(ClientReadinessError::WindowGone)
        );

        let mut lost_after = FakeReadinessHost::new(CLIENT_FOCUS_CONFIRM);
        lost_after.compositor = VecDeque::from([
            (Ok(HELD), Duration::from_millis(1)),
            (
                Ok(CompositorFocus {
                    known: true,
                    keyboard: false,
                    active: Some(false),
                }),
                Duration::from_millis(1),
            ),
        ]);
        lost_after.client = VecDeque::from([(ClientFocus::Ready, Duration::from_millis(2))]);
        assert_eq!(
            ensure_client_ready(&mut lost_after, false),
            Err(ClientReadinessError::FocusLost)
        );
    }

    #[test]
    fn responsive_pending_client_proceeds_after_budget_when_compositor_holds_focus() {
        let mut pending = FakeReadinessHost::new(Duration::from_millis(25))
            .with_outer_remaining(Duration::from_secs(5));
        pending.compositor = VecDeque::from([
            (Ok(HELD), Duration::from_millis(5)),
            (Ok(HELD), Duration::from_millis(1)),
            (Ok(HELD), Duration::from_millis(1)),
        ]);
        pending.client = VecDeque::from([
            (ClientFocus::Pending, Duration::from_millis(5)),
            (ClientFocus::Pending, Duration::from_millis(4)),
        ]);
        assert_eq!(
            ensure_client_ready(&mut pending, false),
            Ok(ClientReadiness::ResponsiveUnconfirmed)
        );
        assert_eq!(pending.client_calls, 2);
        assert_eq!(pending.compositor_calls, 3);
        assert_eq!(
            pending.compositor_timeouts.last().copied(),
            Some(CLIENT_PROBE_STEP_TIMEOUT)
        );

        // When the loop exits immediately after a confirming compositor check
        // (budget hit 0 before another client_focus call), do not double-check.
        let mut already_checked = FakeReadinessHost::new(Duration::from_millis(25))
            .with_outer_remaining(Duration::from_secs(5));
        already_checked.compositor = VecDeque::from([
            (Ok(HELD), Duration::from_millis(5)),
            (Ok(HELD), Duration::from_millis(5)),
        ]);
        already_checked.client = VecDeque::from([(ClientFocus::Pending, Duration::from_millis(5))]);
        assert_eq!(
            ensure_client_ready(&mut already_checked, false),
            Ok(ClientReadiness::ResponsiveUnconfirmed)
        );
        assert_eq!(already_checked.client_calls, 1);
        assert_eq!(already_checked.compositor_calls, 2);
    }

    #[test]
    fn responsive_pending_client_fails_closed_if_focus_lost_or_outer_budget_expired() {
        let mut lost = FakeReadinessHost::new(Duration::from_millis(10))
            .with_outer_remaining(Duration::from_secs(5));
        lost.compositor = VecDeque::from([
            (Ok(HELD), Duration::from_millis(1)),
            (
                Ok(CompositorFocus {
                    known: true,
                    keyboard: false,
                    active: Some(false),
                }),
                Duration::from_millis(1),
            ),
        ]);
        lost.client = VecDeque::from([(ClientFocus::Pending, Duration::from_millis(9))]);
        assert_eq!(
            ensure_client_ready(&mut lost, false),
            Err(ClientReadinessError::FocusLost)
        );

        let mut gone = FakeReadinessHost::new(Duration::from_millis(10))
            .with_outer_remaining(Duration::from_secs(5));
        gone.compositor = VecDeque::from([
            (Ok(HELD), Duration::from_millis(1)),
            (
                Ok(CompositorFocus {
                    known: false,
                    keyboard: false,
                    active: Some(false),
                }),
                Duration::from_millis(1),
            ),
        ]);
        gone.client = VecDeque::from([(ClientFocus::Pending, Duration::from_millis(9))]);
        assert_eq!(
            ensure_client_ready(&mut gone, false),
            Err(ClientReadinessError::WindowGone)
        );

        let mut outer_expired = FakeReadinessHost::new(Duration::from_millis(10));
        outer_expired.compositor = VecDeque::from([(Ok(HELD), Duration::from_millis(1))]);
        outer_expired.client = VecDeque::from([(ClientFocus::Pending, Duration::from_millis(9))]);
        assert_eq!(
            ensure_client_ready(&mut outer_expired, false),
            Err(ClientReadinessError::DeadlineElapsed)
        );
        assert_eq!(outer_expired.compositor_calls, 1);
    }

    #[test]
    fn unresponsive_client_fails_closed_even_with_outer_budget_and_prior_pending() {
        let mut hung = FakeReadinessHost::new(Duration::from_millis(10))
            .with_outer_remaining(Duration::from_secs(5));
        hung.compositor = VecDeque::from([(Ok(HELD), Duration::from_millis(1))]);
        hung.client = VecDeque::from([(ClientFocus::Unresponsive, Duration::from_millis(9))]);
        let err = ensure_client_ready(&mut hung, false).unwrap_err();
        assert_eq!(
            err,
            ClientReadinessError::Unresponsive {
                elapsed: Duration::from_millis(10),
            }
        );
        assert_eq!(hung.compositor_calls, 1);
        assert!(hung.sleeps.is_empty());
        let msg = format_client_readiness_error(7, &err);
        assert!(msg.contains("did not answer AT-SPI"), "{msg}");
        assert!(msg.ends_with("; no input was sent"), "{msg}");

        // A client that initially answered Pending and then hung fails closed.
        let mut wedged_later = FakeReadinessHost::new(Duration::from_millis(20))
            .with_outer_remaining(Duration::from_secs(5));
        wedged_later.compositor = VecDeque::from([
            (Ok(HELD), Duration::from_millis(1)),
            (Ok(HELD), Duration::from_millis(1)),
        ]);
        wedged_later.client = VecDeque::from([
            (ClientFocus::Pending, Duration::from_millis(1)),
            (ClientFocus::Unresponsive, Duration::from_millis(7)),
        ]);
        assert_eq!(
            ensure_client_ready(&mut wedged_later, false),
            Err(ClientReadinessError::Unresponsive {
                elapsed: Duration::from_millis(20),
            })
        );
        assert_eq!(wedged_later.compositor_calls, 2);
    }

    #[test]
    fn post_ready_compositor_recheck_uses_step_timeout_bounded_by_outer_budget() {
        // Readiness slice has 1 ms left when Ready returns, outer call has 5 s.
        let mut tight = FakeReadinessHost::new(Duration::from_millis(5))
            .with_outer_remaining(Duration::from_secs(5));
        tight.compositor = VecDeque::from([
            (Ok(HELD), Duration::from_millis(1)),
            (Ok(HELD), Duration::from_millis(2)),
        ]);
        tight.client = VecDeque::from([(ClientFocus::Ready, Duration::from_millis(3))]);
        assert_eq!(
            ensure_client_ready(&mut tight, false),
            Ok(ClientReadiness::Confirmed)
        );
        assert_eq!(
            tight.compositor_timeouts,
            vec![CLIENT_PROBE_STEP_TIMEOUT, CLIENT_PROBE_STEP_TIMEOUT]
        );

        // Readiness slice hits 0 ms when Ready returns, outer call still has 35 ms left.
        let mut zero_slice = FakeReadinessHost::new(Duration::from_millis(5))
            .with_outer_remaining(Duration::from_millis(40));
        zero_slice.compositor = VecDeque::from([
            (Ok(HELD), Duration::from_millis(1)),
            (Ok(HELD), Duration::from_millis(2)),
        ]);
        zero_slice.client = VecDeque::from([(ClientFocus::Ready, Duration::from_millis(4))]);
        assert_eq!(
            ensure_client_ready(&mut zero_slice, false),
            Ok(ClientReadiness::Confirmed)
        );
        assert_eq!(
            zero_slice.compositor_timeouts,
            vec![Duration::from_millis(40), Duration::from_millis(35)]
        );
    }

    #[test]
    fn gate_expectation_accounts_for_baseline_and_prevents_double_drain() {
        let mut exp = GateExpectation::default();
        assert_eq!(exp.undrained(), 0);

        // 3 prior pointer events + 1 Shift probe + 4 key presses = 8 total.
        exp.record_presses(Some(3), 5);
        assert_eq!(exp.expected, 8);
        assert_eq!(exp.undrained(), 8);

        // In-flight earlier batch: baseline (6) < expected (8), keeps all 8 plus 2 new.
        exp.record_presses(Some(6), 2);
        assert_eq!(exp.expected, 10);

        // Zero added presses must not bump expected even with a higher baseline.
        exp.record_presses(Some(99), 0);
        assert_eq!(exp.expected, 10);

        // Marking drain attempted (e.g. after Incomplete) prevents a second drain.
        exp.mark_drain_attempted(10);
        assert_eq!(exp.undrained(), 0);

        // A later keyboard batch in the same gated scope is still drained.
        exp.record_presses(Some(10), 2);
        assert_eq!(exp.expected, 12);
        assert_eq!(exp.undrained(), 2);

        // Over-large mark clamps to expected.
        exp.mark_drain_attempted(999);
        assert_eq!(exp.drain_attempted_up_to, 12);
        assert_eq!(exp.undrained(), 0);
    }

    #[test]
    fn zero_remaining_and_compositor_errors_refuse_without_sleeping() {
        let mut expired = FakeReadinessHost::new(Duration::ZERO);
        assert_eq!(
            ensure_client_ready(&mut expired, false),
            Err(ClientReadinessError::DeadlineElapsed)
        );
        assert_eq!(expired.compositor_calls, 0);

        let mut errored = FakeReadinessHost::new(CLIENT_FOCUS_CONFIRM);
        errored.compositor = VecDeque::from([(Err("bus closed".into()), Duration::from_millis(1))]);
        let err = ensure_client_ready(&mut errored, false).unwrap_err();
        assert_eq!(
            err,
            ClientReadinessError::CompositorError("bus closed".into())
        );
        assert!(format_client_readiness_error(7, &err).contains("bus closed"));

        // Ready right as the budget hits zero cannot complete the post-check.
        let mut late = FakeReadinessHost::new(Duration::from_millis(5));
        late.compositor = VecDeque::from([(Ok(HELD), Duration::from_millis(1))]);
        late.client = VecDeque::from([(ClientFocus::Ready, Duration::from_millis(4))]);
        assert_eq!(
            ensure_client_ready(&mut late, false),
            Err(ClientReadinessError::DeadlineElapsed)
        );
    }

    #[test]
    fn transient_unresponsive_probe_can_recover_before_deadline() {
        let mut host = FakeReadinessHost::new(Duration::from_millis(100));
        host.compositor = VecDeque::from([
            (Ok(HELD), Duration::from_millis(1)),
            (Ok(HELD), Duration::from_millis(1)),
            (Ok(HELD), Duration::from_millis(1)),
        ]);
        host.client = VecDeque::from([
            (ClientFocus::Unresponsive, Duration::from_millis(10)),
            (ClientFocus::Ready, Duration::from_millis(1)),
        ]);
        assert_eq!(
            ensure_client_ready(&mut host, false),
            Ok(ClientReadiness::Confirmed)
        );
    }

    #[test]
    fn gate_settled_and_verdict_cover_interrupted_short_unreported_and_ok() {
        assert!(gate_settled(0, 0, 0));
        assert!(!gate_settled(3, 0, 4));
        assert!(gate_settled(4, 0, 4));
        assert!(gate_settled(5, 0, 4));
        assert!(gate_settled(0, 1, 4));

        assert_eq!(classify_gate_verdict(true, 4, Ok((4, 0))), None);
        assert_eq!(classify_gate_verdict(true, 4, Ok((5, 0))), None);
        // A failed body with zero drops keeps its own error instead of Short.
        assert_eq!(classify_gate_verdict(false, 4, Ok((0, 0))), None);

        let short = classify_gate_verdict(true, 4, Ok((0, 0))).unwrap();
        assert_eq!(
            short,
            GateVerdictError::Short {
                passed: 0,
                expected: 4,
            }
        );
        let msg = format_gate_verdict_error(7, &short);
        assert!(msg.starts_with("input_unverified:"), "{msg}");
        assert!(msg.contains("0 passed event(s)"), "{msg}");
        assert!(msg.contains("4 key press(es)"), "{msg}");

        let interrupted = classify_gate_verdict(true, 4, Ok((1, 2))).unwrap();
        assert_eq!(
            format_gate_verdict_error(7, &interrupted),
            "input_interrupted: focus left window 7 while its input was sent; KWin held back \
             2 event(s), which reached no other window, after 1 reached window 7"
        );

        let unreported = classify_gate_verdict(true, 4, Err("no reply".into())).unwrap();
        assert!(format_gate_verdict_error(7, &unreported)
            .starts_with("input_unverified: KWin's input gate for window 7"));
    }

    #[test]
    fn supports_key_readback_skips_blank_newlines_and_tabs() {
        assert!(supports_key_readback("R3-"));
        assert!(supports_key_readback("hello world"));
        assert!(!supports_key_readback(""));
        assert!(!supports_key_readback("   "));
        assert!(!supports_key_readback("a\nb"));
        assert!(!supports_key_readback("a\r\nb"));
        assert!(!supports_key_readback("a\rb"));
        assert!(!supports_key_readback("a\tb"));
    }

    struct FakeReadbackHost {
        remaining: Duration,
        reads: VecDeque<(ReadbackValue, Duration)>,
        focus: VecDeque<(bool, Duration)>,
        sleeps: Vec<Duration>,
        read_calls: usize,
        focus_calls: usize,
    }

    impl FakeReadbackHost {
        fn new(remaining: Duration) -> Self {
            Self {
                remaining,
                reads: VecDeque::new(),
                focus: VecDeque::new(),
                sleeps: Vec::new(),
                read_calls: 0,
                focus_calls: 0,
            }
        }
    }

    impl ReadbackHost for FakeReadbackHost {
        fn remaining(&mut self) -> Duration {
            self.remaining
        }

        fn read(&mut self, timeout: Duration) -> ReadbackValue {
            self.read_calls += 1;
            let (value, cost) = self.reads.pop_front().expect("unexpected read call");
            self.remaining = self.remaining.saturating_sub(cost.min(timeout));
            value
        }

        fn still_focused(&mut self, timeout: Duration) -> bool {
            self.focus_calls += 1;
            let (held, cost) = self
                .focus
                .pop_front()
                .expect("unexpected still_focused call");
            self.remaining = self.remaining.saturating_sub(cost.min(timeout));
            held
        }

        fn sleep(&mut self, duration: Duration) {
            self.sleeps.push(duration);
            self.remaining = self.remaining.saturating_sub(duration);
        }
    }

    #[test]
    fn poll_readback_guarded_confirms_async_update_and_stops_immediately() {
        let before = ReadbackValue::Complete("base:A0-R1-R2-".into());
        let mut host = FakeReadbackHost::new(Duration::from_millis(200));
        host.reads = VecDeque::from([
            (before.clone(), Duration::from_millis(2)),
            (
                ReadbackValue::Complete("base:A0-R1-R2-R3-".into()),
                Duration::from_millis(2),
            ),
        ]);
        host.focus = VecDeque::from([(true, Duration::from_millis(1))]);

        let out = poll_readback_guarded("R3-", &before, &mut host);
        assert_eq!(
            out,
            GuardedReadback {
                verdict: ReadbackVerdict::Confirmed {
                    seen: "base:A0-R1-R2-R3-".into(),
                },
                focus_lost: false,
            }
        );
        assert_eq!(host.read_calls, 2);
        assert_eq!(host.focus_calls, 1);
        assert_eq!(host.sleeps, vec![KEY_READBACK_INTERVAL]);
    }

    #[test]
    fn poll_readback_guarded_reports_focus_loss_without_sleeping() {
        let before = ReadbackValue::Complete("base:A0-".into());
        let mut host = FakeReadbackHost::new(Duration::from_millis(200));
        host.reads = VecDeque::from([(before.clone(), Duration::from_millis(2))]);
        host.focus = VecDeque::from([(false, Duration::from_millis(1))]);

        let out = poll_readback_guarded("S1-", &before, &mut host);
        assert_eq!(
            out,
            GuardedReadback {
                verdict: ReadbackVerdict::Mismatch {
                    seen: "base:A0-".into(),
                    unchanged: true,
                },
                focus_lost: true,
            }
        );
        assert!(host.sleeps.is_empty());
        let msg = format_focus_lost_after_send(7, 3);
        assert!(msg.starts_with("input_unverified:"), "{msg}");
        assert!(msg.contains("3 character(s)"), "{msg}");
    }

    #[test]
    fn poll_readback_guarded_reports_mismatch_when_focus_held_until_budget() {
        let before = ReadbackValue::Complete("base:A0-".into());
        let mut host = FakeReadbackHost::new(Duration::from_millis(30));
        host.reads = VecDeque::from([
            (before.clone(), Duration::from_millis(2)),
            (before.clone(), Duration::from_millis(5)),
        ]);
        host.focus = VecDeque::from([(true, Duration::from_millis(1))]);

        let out = poll_readback_guarded("S1-", &before, &mut host);
        assert_eq!(
            out,
            GuardedReadback {
                verdict: ReadbackVerdict::Mismatch {
                    seen: "base:A0-".into(),
                    unchanged: true,
                },
                focus_lost: false,
            }
        );
    }

    #[test]
    fn poll_readback_guarded_stops_on_unavailable_and_skips_unsupported_text() {
        let before = ReadbackValue::Complete("base".into());
        let mut host = FakeReadbackHost::new(Duration::from_millis(200));
        host.reads = VecDeque::from([(ReadbackValue::Unavailable, Duration::from_millis(1))]);
        assert_eq!(
            poll_readback_guarded("x", &before, &mut host),
            GuardedReadback {
                verdict: ReadbackVerdict::Unverifiable,
                focus_lost: false,
            }
        );
        assert_eq!(host.focus_calls, 0);
        assert!(host.sleeps.is_empty());

        let mut skipped = FakeReadbackHost::new(Duration::from_millis(200));
        assert_eq!(
            poll_readback_guarded("hi\n", &before, &mut skipped),
            GuardedReadback {
                verdict: ReadbackVerdict::Unverifiable,
                focus_lost: false,
            }
        );
        assert_eq!(skipped.read_calls, 0);
    }
}

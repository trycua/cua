// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! May background input go to this exact window now? Native code gathers the facts and core
//! decides, before anything is sent.

mod facts;

use super::{px_frame, timing::Steps};
use crate::{
    ax::{
        bindings::AXUIElementRef,
        exact_target::{
            assemble_background_facts, ax_frame_matches_bounds, gather_ax_background_facts_within,
            in_parentless_menu, AxGatherOutcome, AxWindowId, GATE_PHASE_AX, GATE_PHASE_INIT,
            GATE_PHASE_PANEL_SERVICE, GATE_PHASE_SESSION_LOCK, GATE_PHASE_WINDOWSERVER,
        },
        responsiveness::{AxIpcStop, MIN_UNRESPONSIVE_TIMEOUT_SECONDS},
        snapshot::RetainedElement,
    },
    windows::{ActionWindowSnapshot, WindowDescription},
};
use cua_driver_core::{
    action_record::EscalationKind,
    background_input::{
        decide_background_input, decide_background_input_under_lock, decide_with_retry,
        refusal_codes, BackgroundAction, BackgroundInputDecision, BackgroundRefusal,
        BackgroundTargetFacts, ElementAncestry, ExactWindowTarget, RetryPolicy,
    },
    desktop_state::{desktop, DesktopSnapshot},
    os::{Refusal, RefusalCode},
};
pub(super) use facts::Probe;
use facts::{LiveFacts, SharedWindow};
use std::{
    future::Future,
    sync::{atomic::Ordering, Arc, Mutex},
    time::{Duration, Instant},
};

/// The gather loop stops by itself within this time.
pub(super) const COOPERATIVE_BUDGET: Duration = RetryPolicy::DEFAULT.unresponsive_budget;
/// Headroom reserved between the cooperative deadline and the outer hard timer
/// so a clamped tail IPC can settle without misattributing a WindowServer wait.
pub(super) const COOPERATIVE_MARGIN: Duration = Duration::from_millis(500);
/// The answer is a refusal when a stalled native call keeps it from stopping.
pub(crate) const HARD_DEADLINE: Duration = COOPERATIVE_BUDGET.saturating_add(COOPERATIVE_MARGIN);

/// How one gate ran, for the log.
#[derive(Clone, Copy, Default)]
struct Ran {
    gathers: u64,
    ax_ms: u64,
    lock_ms: u64,
    /// All of it, waiting included.
    wall_ms: u64,
    saw_unresponsive: bool,
    ax_timed_out: bool,
    lock_timed_out: bool,
}

impl Ran {
    fn from_probe(probe: &Probe) -> Self {
        Self {
            gathers: probe.gathers(),
            ax_ms: probe.ax_ms(),
            lock_ms: probe.lock_ms(),
            wall_ms: 0,
            saw_unresponsive: probe.unresponsive.load(Ordering::Acquire),
            ax_timed_out: probe.ax_timed_out(),
            lock_timed_out: probe.lock_timed_out(),
        }
    }
}

/// Retry policy that avoids starting another `app_unresponsive` gather when the
/// remaining cooperative budget would fall below `MIN_UNRESPONSIVE_TIMEOUT_SECONDS`.
fn gate_retry_policy() -> RetryPolicy {
    let min_slice = Duration::from_secs_f32(MIN_UNRESPONSIVE_TIMEOUT_SECONDS);
    RetryPolicy {
        unresponsive_budget: RetryPolicy::DEFAULT
            .unresponsive_budget
            .saturating_sub(min_slice),
        ..RetryPolicy::DEFAULT
    }
}

/// An admitted background action, with what the gate read about its window.
pub(crate) struct Admitted {
    pub(crate) under_lock: bool,
    /// The gate paused and read the facts again.
    pub(crate) retried: bool,
    pub(crate) window: Option<WindowDescription>,
    pub(crate) focused_window: Option<AxWindowId>,
    pub(crate) ax_target_exact: bool,
    /// The desktop's epochs right before the final gather.
    pub(crate) epoch: u64,
    pub(crate) windows_epoch: u64,
    pub(crate) facts: BackgroundTargetFacts,
}

/// Summary returned by [`Asked::admit_from_with_budget`] so follow-up
/// pre-delivery checks (such as popup-button refusal) can reuse the gate's
/// lock, exact-window, and focused-window proofs without re-reading AX.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SnapshotGateOutcome {
    pub(super) under_lock: bool,
    pub(super) ax_target_exact: bool,
    pub(super) focused_window: Option<AxWindowId>,
}

/// A refused one. `facts` are missing when the gate ran out of time.
pub(crate) struct Refused {
    refusal: Refusal,
    facts: Option<BackgroundTargetFacts>,
}

impl Refused {
    pub(crate) fn refusal(self) -> Refusal {
        self.refusal
    }

    /// Whether the same facts let `action` through.
    pub(crate) fn allows(&self, asked: Asked, action: BackgroundAction) -> bool {
        let decide = |facts| decide_background_input(asked.target(), facts, action);
        self.facts
            .as_ref()
            .map(decide)
            .is_some_and(|d| d.is_execute())
    }
}

/// What a background action needs from its window.
#[derive(Clone, Copy)]
pub(crate) struct Asked {
    pub(crate) pid: i32,
    pub(crate) window_id: u32,
    pub(crate) action: BackgroundAction,
    /// Keys may go out while the session is locked.
    pub(crate) locked_input: bool,
    /// Reuse a fresh observer-backed `WindowDescriptionCache` entry on the
    /// first gather when live AX confirms ownership under unchanged epochs and
    /// cache invalidation token.
    pub(crate) allow_cached_window: bool,
}

/// Verified outcome of the observer-backed speculative pixel-click fast path.
pub(crate) struct SpeculativeClickHit {
    pub(crate) frame: px_frame::WindowPxFrame,
    pub(crate) source: &'static str,
    pub(crate) window: WindowDescription,
    pub(crate) focused_window: Option<AxWindowId>,
    pub(crate) px_ms: u64,
    pub(crate) gate_ms: u64,
    pub(crate) ax_ms: u64,
    pub(crate) lock_ms: u64,
}

/// Timeout refusal and telemetry from [`Asked::admit_speculative_pixel_click`].
pub(crate) struct SpeculativeClickTimeout {
    pub(crate) refusal: Refusal,
    pub(crate) stop: &'static str,
    pub(crate) px_ms: u64,
    pub(crate) gate_ms: u64,
    pub(crate) ax_ms: u64,
    pub(crate) lock_ms: u64,
    pub(crate) gathers: u64,
}

/// Result of [`Asked::admit_speculative_pixel_click`].
pub(crate) enum SpeculativeClickOutcome {
    Accepted(Box<SpeculativeClickHit>),
    Fallback,
    TimedOut(Box<SpeculativeClickTimeout>),
}

#[allow(clippy::too_many_arguments)]
fn speculative_click_accepted(
    target: ExactWindowTarget,
    desc: &WindowDescription,
    outcome: &AxGatherOutcome,
    before: &DesktopSnapshot,
    after: &DesktopSnapshot,
    expected_obs_gen: u64,
    after_obs_gen: Option<u64>,
    expected_token: (u64, u64),
    after_token: (u64, u64),
) -> bool {
    if !(outcome.ax.ax_window_present
        && outcome.ax_target_exact
        && outcome.ax.target_minimized == Some(false)
        && outcome.ax.app_hidden == Some(false)
        && !outcome.ax.app_unresponsive
        && !outcome.ax.screen_locked
        && !outcome.lock_probe_timed_out
        && outcome.ipc_stop.is_none()
        && outcome
            .target_frame
            .is_some_and(|frame| ax_frame_matches_bounds(frame, &desc.bounds))
        && after.connected
        && after.epoch == before.epoch
        && after.windows_epoch == before.windows_epoch
        && after_obs_gen == Some(expected_obs_gen)
        && after_token == expected_token)
    {
        return false;
    }
    let assembled = assemble_background_facts(desc.pid, Some(desc), outcome.ax.clone());
    decide_background_input(target, &assembled, BackgroundAction::WindowPointer).is_execute()
}

impl Asked {
    pub(crate) fn new(pid: i32, window_id: u32, action: BackgroundAction) -> Self {
        Self {
            pid,
            window_id,
            action,
            locked_input: false,
            allow_cached_window: false,
        }
    }

    fn target(self) -> ExactWindowTarget {
        ExactWindowTarget {
            pid: self.pid as u32,
            window_id: self.window_id.into(),
        }
    }

    fn refused(self, refusal: BackgroundRefusal) -> Refusal {
        gate_refusal(self.pid, self.window_id, refusal)
    }

    /// Gather fresh facts and decide. Blocks; the first gather reuses `window`.
    pub(crate) fn decide(
        self,
        element: Option<usize>,
        window: Option<WindowDescription>,
    ) -> Result<Admitted, Refusal> {
        let decided = self
            .decide_within_anchored(element, window, &Arc::default(), Instant::now())
            .0;
        decided.map_err(Refused::refusal)
    }

    fn decide_within_anchored(
        self,
        element: Option<usize>,
        window: Option<WindowDescription>,
        probe: &Arc<Probe>,
        anchor: Instant,
    ) -> (Result<Admitted, Refused>, Ran) {
        self.decide_within_anchored_shared(element, window, None, probe, anchor)
    }

    fn decide_within_anchored_shared(
        self,
        element: Option<usize>,
        window: Option<WindowDescription>,
        shared_window: Option<SharedWindow>,
        probe: &Arc<Probe>,
        anchor: Instant,
    ) -> (Result<Admitted, Refused>, Ran) {
        let mut source = LiveFacts::new_anchored_shared(
            self,
            element,
            window,
            shared_window,
            Arc::clone(probe),
            anchor,
        );
        let menu_open = || {
            let Some(ptr) = element else {
                return false;
            };
            probe.phase.store(GATE_PHASE_AX, Ordering::Release);
            if !unsafe { in_parentless_menu(ptr as AXUIElementRef) } {
                return false;
            }
            probe
                .phase
                .store(GATE_PHASE_WINDOWSERVER, Ordering::Release);
            crate::windows::menu_window_ids(self.pid).is_some_and(|ids| !ids.is_empty())
        };
        let (facts, decision, report) =
            decide_with_retry(&mut source, gate_retry_policy(), |facts| {
                self.judge(facts, probe, menu_open)
            });
        if let Some(stop) = probe.label(&facts) {
            tracing::warn!(self.pid, self.window_id, stop, "the gate ran out of time");
        }
        let ran = Ran {
            gathers: report.gathers.into(),
            ax_ms: source.ax_ms,
            lock_ms: source.lock_ms,
            wall_ms: 0,
            saw_unresponsive: facts.app_unresponsive || probe.unresponsive.load(Ordering::Acquire),
            ax_timed_out: probe.ax_timed_out(),
            lock_timed_out: probe.lock_timed_out(),
        };
        let answer = match decision {
            BackgroundInputDecision::Execute { .. } => Ok(Admitted {
                under_lock: self.locked_input && facts.screen_locked,
                retried: report.gathers > 1,
                window: source.window.take(),
                focused_window: source.focused_window.take(),
                ax_target_exact: source.ax_target_exact,
                epoch: source.desktop.epoch,
                windows_epoch: source.desktop.windows_epoch,
                facts,
            }),
            BackgroundInputDecision::Refuse(refusal) => Err(Refused {
                refusal: self.refused(refusal),
                facts: Some(facts),
            }),
        };
        (answer, ran)
    }

    /// One decision for one set of facts. A gather that ran out of time proves
    /// nothing about the window, so it refuses with no advice.
    fn judge(
        self,
        facts: &BackgroundTargetFacts,
        probe: &Probe,
        menu_open: impl FnOnce() -> bool,
    ) -> BackgroundInputDecision {
        let target = self.target();
        let answered = !facts.app_unresponsive;
        if probe.cancelled() || probe.lock_timed_out() && answered && !facts.screen_locked {
            return BackgroundInputDecision::Refuse(timed_out(Stalled::LockProbe));
        }
        // Handle a timed-out WindowServer description before `screen_locked` so
        // an unanswered lookup never reports `window_not_found`. When both AX
        // and WS timed out (AX ran first on the speculative-cache path), keep
        // `Stalled::App` precedence.
        if probe.ws_timed_out() && answered {
            let stalled = if probe.ax_timed_out() {
                Stalled::App
            } else {
                Stalled::WindowServer
            };
            return BackgroundInputDecision::Refuse(timed_out(stalled));
        }
        // The lock explains every fact that is missing under it.
        if facts.screen_locked {
            return if self.locked_input {
                decide_background_input_under_lock(target, facts, self.action)
            } else {
                decide_background_input(target, facts, self.action)
            };
        }
        if probe.ax_timed_out() && answered {
            return BackgroundInputDecision::Refuse(timed_out(Stalled::App));
        }
        // Is a menu of the app still on screen, so that a refusal does not
        // leave it open silently? A blocked app answers none of these reads.
        let menu_open = facts.element == ElementAncestry::Unproven && answered && menu_open();
        decide_with_open_menu(target, facts, self.action, menu_open)
    }

    /// [`Self::judge`] with only the incomplete-probe flags set, for peer-module tests.
    #[cfg(test)]
    pub(crate) fn judge_incomplete(
        self,
        facts: &BackgroundTargetFacts,
        lock_timed_out: bool,
        ax_timed_out: bool,
        menu_open: impl FnOnce() -> bool,
    ) -> BackgroundInputDecision {
        let probe = Probe::default();
        probe.incomplete(lock_timed_out, ax_timed_out);
        self.judge(facts, &probe, menu_open)
    }

    /// [`Self::decide`] off the async runtime. The worker keeps the element alive and stops at its
    /// next step when the wait ends.
    pub(crate) async fn admit(
        self,
        element: Option<usize>,
        window: Option<WindowDescription>,
    ) -> Result<Admitted, Refusal> {
        let admitted = self.admit_or_facts(element, window).await;
        admitted.map_err(Refused::refusal)
    }

    /// [`Self::admit`], keeping what a refusal was decided on.
    pub(crate) async fn admit_or_facts(
        self,
        element: Option<usize>,
        window: Option<WindowDescription>,
    ) -> Result<Admitted, Refused> {
        self.admit_timed(element, window).await.0
    }

    async fn admit_timed(
        self,
        element: Option<usize>,
        window: Option<WindowDescription>,
    ) -> (Result<Admitted, Refused>, Ran) {
        self.admit_timed_within(element, window, HARD_DEADLINE, Instant::now())
            .await
    }

    async fn admit_timed_within(
        self,
        element: Option<usize>,
        window: Option<WindowDescription>,
        hard_limit: Duration,
        anchor: Instant,
    ) -> (Result<Admitted, Refused>, Ran) {
        self.admit_timed_within_shared(element, window, None, hard_limit, anchor)
            .await
    }

    async fn admit_timed_within_shared(
        self,
        element: Option<usize>,
        window: Option<WindowDescription>,
        shared_window: Option<SharedWindow>,
        hard_limit: Duration,
        anchor: Instant,
    ) -> (Result<Admitted, Refused>, Ran) {
        let call_started = Instant::now();
        if hard_limit.is_zero() {
            tracing::warn!(
                self.pid,
                self.window_id,
                stop = Stalled::WindowServer.label(),
                "the gate started with no remaining budget"
            );
            let refused = Refused {
                refusal: self.refused(timed_out(Stalled::WindowServer)),
                facts: None,
            };
            return (Err(refused), Ran::default());
        }
        let element = element.map(|ptr| unsafe { RetainedElement::retain(ptr) });
        let decided = within_probe(hard_limit, move |probe| {
            let element = element.as_ref().map(RetainedElement::as_ptr);
            self.decide_within_anchored_shared(element, window, shared_window, probe, anchor)
        });
        let (answer, mut ran) = decided.await.unwrap_or_else(|(stalled, probe)| {
            let stop = stalled.label();
            tracing::warn!(self.pid, self.window_id, stop, "the gate never answered");
            let refused = Refused {
                refusal: self.refused(timed_out(stalled)),
                facts: None,
            };
            (Err(refused), Ran::from_probe(&probe))
        });
        ran.wall_ms = call_started.elapsed().as_millis() as u64;
        (answer, ran)
    }

    /// Observer-backed speculative fast path for background window-pixel clicks
    /// (zero `CGWindowList*` IPC on hit). Resolves the frame without capturing,
    /// batches `AXMinimized`/`AXPosition`/`AXSize` in one AX round trip, and
    /// accepts only when the live AX frame matches `desc.bounds` within `0.5 pt`
    /// while desktop epochs, geometry observer generation, and cache
    /// invalidation token all stayed unchanged.
    ///
    /// Anchored to `started` + [`HARD_DEADLINE`] / [`COOPERATIVE_BUDGET`] so a
    /// slow speculative attempt cannot push a subsequent Path-2 fallback past
    /// the shared hard deadline.
    pub(crate) async fn admit_speculative_pixel_click(
        self,
        desc: WindowDescription,
        snap_before: DesktopSnapshot,
        obs_gen: u64,
        token: (u64, u64),
        started: Instant,
    ) -> SpeculativeClickOutcome {
        struct SpeculativeEvaluated {
            frame: px_frame::WindowPxFrame,
            source: &'static str,
            frame_ms: u64,
            outcome: AxGatherOutcome,
            after: DesktopSnapshot,
            after_obs_gen: Option<u64>,
            after_token: (u64, u64),
        }
        enum SpeculativeWork {
            FrameTimedOut { frame_ms: u64, stalled: Stalled },
            FrameMissed { frame_ms: u64 },
            Evaluated(Box<SpeculativeEvaluated>),
        }

        let make_timeout =
            |stalled: Stalled, px_ms: u64, wall_ms: u64, ax_ms: u64, lock_ms: u64, gathers: u64| {
                let stop = stalled.label();
                let px_ms = px_ms.min(wall_ms);
                SpeculativeClickOutcome::TimedOut(Box::new(SpeculativeClickTimeout {
                    refusal: self.refused(timed_out(stalled)),
                    stop,
                    px_ms,
                    gate_ms: wall_ms.saturating_sub(px_ms),
                    ax_ms,
                    lock_ms,
                    gathers,
                }))
            };

        let hard_deadline = started + HARD_DEADLINE;
        let coop_deadline = started + COOPERATIVE_BUDGET;
        let now = Instant::now();
        let remaining = hard_deadline.saturating_duration_since(now);
        if remaining.is_zero() || now >= coop_deadline {
            let wall_ms = now.saturating_duration_since(started).as_millis() as u64;
            return make_timeout(Stalled::WindowServer, 0, wall_ms, 0, 0, 0);
        }

        let worker_desc = desc.clone();
        let ran = within_probe(remaining, move |probe| {
            if probe.cancelled() {
                return SpeculativeWork::FrameMissed { frame_ms: 0 };
            }
            probe
                .phase
                .store(GATE_PHASE_WINDOWSERVER, Ordering::Release);
            let frame_started = Instant::now();
            let resolved = px_frame::try_resolve_frame_without_capture_within(
                &worker_desc,
                hard_deadline,
                Some(&probe.phase),
            );
            let frame_ms = frame_started.elapsed().as_millis() as u64;
            let (frame, source) = match resolved {
                px_frame::FrameWithoutCapture::TimedOut(stalled) => {
                    return SpeculativeWork::FrameTimedOut { frame_ms, stalled };
                }
                px_frame::FrameWithoutCapture::NeedsCapture => {
                    return SpeculativeWork::FrameMissed { frame_ms };
                }
                px_frame::FrameWithoutCapture::Ready(frame, source) => (frame, source),
            };
            if probe.cancelled() || Instant::now() >= coop_deadline {
                return SpeculativeWork::FrameMissed { frame_ms };
            }
            probe.record_gather();
            let outcome = gather_ax_background_facts_within(
                self.pid,
                self.window_id,
                None,
                false,
                false,
                Some(coop_deadline),
                Some(&probe.cancel),
                Some(&probe.phase),
                true,
            );
            probe.add_ax_ms(outcome.ax_ms);
            probe.add_lock_ms(outcome.lock_ms);
            if outcome.ax.app_unresponsive {
                probe.unresponsive.store(true, Ordering::Release);
            }
            let after = desktop().snapshot();
            let after_obs_gen = crate::events::active_geometry_observer_generation(self.pid as u32);
            let after_token = crate::windows::window_description_invalidation_token(self.window_id);
            SpeculativeWork::Evaluated(Box::new(SpeculativeEvaluated {
                frame,
                source,
                frame_ms,
                outcome,
                after,
                after_obs_gen,
                after_token,
            }))
        })
        .await;
        let finished = Instant::now();
        let wall_ms = finished.saturating_duration_since(started).as_millis() as u64;
        let budget_exhausted = finished >= hard_deadline || finished >= coop_deadline;
        match ran {
            Ok(SpeculativeWork::Evaluated(eval))
                if speculative_click_accepted(
                    self.target(),
                    &desc,
                    &eval.outcome,
                    &snap_before,
                    &eval.after,
                    obs_gen,
                    eval.after_obs_gen,
                    token,
                    eval.after_token,
                ) =>
            {
                let px_ms = eval.frame_ms.min(wall_ms);
                let gate_ms = wall_ms.saturating_sub(px_ms);
                SpeculativeClickOutcome::Accepted(Box::new(SpeculativeClickHit {
                    frame: eval.frame,
                    source: eval.source,
                    window: desc,
                    focused_window: eval.outcome.focused_window,
                    px_ms,
                    gate_ms,
                    ax_ms: eval.outcome.ax_ms,
                    lock_ms: eval.outcome.lock_ms,
                }))
            }
            Ok(SpeculativeWork::Evaluated(eval)) if budget_exhausted => {
                let stalled = zero_budget_stalled(
                    eval.outcome.ax.app_unresponsive,
                    eval.outcome.ipc_stop == Some(AxIpcStop::Timeout),
                    eval.outcome.lock_probe_timed_out,
                );
                tracing::warn!(
                    self.pid,
                    self.window_id,
                    stop = stalled.label(),
                    "the speculative gate ran out of budget before fallback"
                );
                make_timeout(
                    stalled,
                    eval.frame_ms,
                    wall_ms,
                    eval.outcome.ax_ms,
                    eval.outcome.lock_ms,
                    1,
                )
            }
            Ok(SpeculativeWork::FrameTimedOut { frame_ms, stalled }) => {
                make_timeout(stalled, frame_ms, wall_ms, 0, 0, 0)
            }
            Ok(SpeculativeWork::FrameMissed { frame_ms }) if budget_exhausted => {
                make_timeout(Stalled::WindowServer, frame_ms, wall_ms, 0, 0, 0)
            }
            Ok(_) => SpeculativeClickOutcome::Fallback,
            Err((stalled, probe)) => {
                tracing::warn!(
                    self.pid,
                    self.window_id,
                    stop = stalled.label(),
                    "the speculative gate never answered"
                );
                make_timeout(
                    stalled,
                    0,
                    wall_ms,
                    probe.ax_ms(),
                    probe.lock_ms(),
                    probe.gathers(),
                )
            }
        }
    }

    /// Run the gate and `lookup` of its window concurrently, both anchored to
    /// `started` + [`HARD_DEADLINE`]. The answer counts only through
    /// [`Self::admit_from`]. A failed lookup stops the gate, and a terminal
    /// gate timeout or deadline expiry stops a still-pending lookup. Publishes
    /// the `WindowDescription` returned by `lookup` as soon as it resolves so
    /// an in-flight retry gather can reuse it without re-issuing `describe_window`.
    pub(crate) async fn beside_with_window<T>(
        self,
        started: Instant,
        lookup: impl Future<Output = Result<T, Refusal>>,
        extract_window: impl FnOnce(&T) -> Option<WindowDescription>,
    ) -> Result<(T, Early), Refusal> {
        let deadline = started + HARD_DEADLINE;
        let shared_window: SharedWindow = Arc::new(Mutex::new(None));
        let gate_window = Arc::clone(&shared_window);
        let gate = async move {
            let stamp = Stamp::now(self.pid);
            let remaining = deadline.saturating_duration_since(Instant::now());
            let (answer, ran) = if remaining.is_zero() {
                let refused = Refused {
                    refusal: windowserver_timeout_refusal(self.pid, self.window_id),
                    facts: None,
                };
                (Err(refused), Ran::default())
            } else {
                self.admit_timed_within_shared(None, None, Some(gate_window), remaining, started)
                    .await
            };
            Early {
                started,
                deadline,
                stamp,
                answer,
                ran,
            }
        };
        let lookup = async move {
            let found = lookup.await?;
            if let Some(desc) = extract_window(&found) {
                *shared_window
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(desc);
            }
            Ok(found)
        };
        self.together_bounded(lookup, gate, deadline, Instant::now())
            .await
    }

    /// Both at the same time; a failed lookup ends the wait for the gate, and a
    /// terminal (fact-less) gate refusal or `deadline` expiry drops a
    /// still-pending lookup instead of overshooting `HARD_DEADLINE`.
    async fn together_bounded<T>(
        self,
        lookup: impl Future<Output = Result<T, Refusal>>,
        gate: impl Future<Output = Early>,
        deadline: Instant,
        now: Instant,
    ) -> Result<(T, Early), Refusal> {
        let timeout_refusal = |stalled: Stalled| {
            tracing::warn!(
                self.pid,
                self.window_id,
                stop = stalled.label(),
                "background lookup timed out"
            );
            self.refused(timed_out(stalled))
        };
        tokio::pin!(lookup);
        tokio::pin!(gate);
        let lookup_deadline = tokio::time::sleep(deadline.saturating_duration_since(now));
        tokio::pin!(lookup_deadline);
        let early = tokio::select! {
            biased;
            found = &mut lookup => {
                let found = found?;
                let early = gate.await;
                return Ok((found, early));
            }
            early = &mut gate => early,
            () = &mut lookup_deadline => {
                return Err(timeout_refusal(Stalled::WindowServer));
            }
        };
        if early
            .answer
            .as_ref()
            .is_err_and(|refused| refused.facts.is_none())
        {
            let Err(refused) = early.answer else {
                unreachable!("checked Err above");
            };
            return Err(refused.refusal);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timeout_refusal(early.zero_budget_stalled()));
        }
        match tokio::time::timeout(remaining, lookup).await {
            Ok(found) => Ok((found?, early)),
            Err(_) => Err(timeout_refusal(Stalled::WindowServer)),
        }
    }

    async fn resolve_early_or_admit<F>(
        self,
        early: Option<Early>,
        stamp: Stamp,
        window: Option<&WindowDescription>,
        now: Instant,
        readmit: impl FnOnce(Duration, Instant) -> F,
    ) -> (Result<Admitted, Refused>, Ran)
    where
        F: Future<Output = (Result<Admitted, Refused>, Ran)>,
    {
        let Some(early) = early else {
            return readmit(HARD_DEADLINE, now).await;
        };
        let early_started = early.started;
        let early_deadline = early.deadline;
        let early_ran = early.ran;
        let zero_stalled = early.zero_budget_stalled();
        if let Some(answered) = early.still(stamp, window) {
            return answered;
        }
        let remaining_hard = early_deadline.saturating_duration_since(now);
        let coop_deadline = early_started + COOPERATIVE_BUDGET;
        if remaining_hard.is_zero() || now >= coop_deadline {
            let stop = zero_stalled.label();
            tracing::warn!(
                self.pid,
                self.window_id,
                stop,
                "the gate ran out of budget before re-check"
            );
            let refused = Refused {
                refusal: self.refused(timed_out(zero_stalled)),
                facts: None,
            };
            return (Err(refused), early_ran);
        }
        let (answer, mut timed) = readmit(remaining_hard, early_started).await;
        timed.wall_ms = timed.wall_ms.saturating_add(early_ran.wall_ms);
        (answer, timed)
    }

    /// The gate for a caller that already described the window, with what it said while the window
    /// was looked up. Returns whether the keys go out under a lock.
    pub(crate) async fn admit_from(
        self,
        snapshot: &mut ActionWindowSnapshot,
        element: Option<usize>,
        early: Option<Early>,
        steps: &mut Steps,
    ) -> Result<bool, Refusal> {
        self.admit_from_inner(snapshot, element, early, None, steps)
            .await
            .map(|outcome| outcome.under_lock)
    }

    /// Like [`Self::admit_from`], anchored to `budget_anchor` so follow-up
    /// checks share the single [`HARD_DEADLINE`] budget, and returning the
    /// gate's lock, exact-window, and focused-window proofs.
    pub(super) async fn admit_from_with_budget(
        self,
        snapshot: &mut ActionWindowSnapshot,
        element: Option<usize>,
        budget_anchor: Instant,
        steps: &mut Steps,
    ) -> Result<SnapshotGateOutcome, Refusal> {
        self.admit_from_inner(snapshot, element, None, Some(budget_anchor), steps)
            .await
    }

    async fn admit_from_inner(
        self,
        snapshot: &mut ActionWindowSnapshot,
        element: Option<usize>,
        early: Option<Early>,
        budget_anchor: Option<Instant>,
        steps: &mut Steps,
    ) -> Result<SnapshotGateOutcome, Refusal> {
        let window = snapshot.cached_window_description(self.window_id).cloned();
        let readmit_window = window.clone();
        let now = Instant::now();
        let (admitted, timed) = self
            .resolve_early_or_admit(
                early,
                Stamp::now(self.pid),
                window.as_ref(),
                now,
                move |hard_limit, anchor| async move {
                    let (hard_limit, anchor) = match budget_anchor {
                        Some(budget) => {
                            let budget = budget.min(now);
                            let remaining = (budget + HARD_DEADLINE).saturating_duration_since(now);
                            (hard_limit.min(remaining), anchor.min(budget))
                        }
                        None => (hard_limit, anchor),
                    };
                    self.admit_timed_within(element, readmit_window, hard_limit, anchor)
                        .await
                },
            )
            .await;
        for (step, value) in [
            ("aim_gate_ms", timed.wall_ms),
            ("aim_gate_ax_ms", timed.ax_ms),
            ("aim_gate_lock_ms", timed.lock_ms),
            ("aim_gate_gathers", timed.gathers),
        ] {
            steps.put(step, value);
        }
        let admitted = match admitted {
            Ok(admitted) => admitted,
            Err(refused) => {
                let refusal = refused.refusal();
                steps.set_stop(refusal_stop(&refusal));
                return Err(refusal);
            }
        };
        if admitted.retried {
            snapshot.invalidate_after_mutation();
        }
        if let Some(window) = admitted.window {
            snapshot.seed_window_description(window);
        }
        snapshot.seed_focused_window(admitted.focused_window, admitted.epoch);
        Ok(SnapshotGateOutcome {
            under_lock: admitted.under_lock,
            ax_target_exact: admitted.ax_target_exact,
            focused_window: admitted.focused_window,
        })
    }
}

/// What tells that nothing the gate read has changed: the desktop's epochs and
/// the observer of the app that feeds them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    connected: bool,
    epoch: u64,
    windows_epoch: u64,
    observer: Option<u64>,
}

impl Stamp {
    fn now(pid: i32) -> Self {
        let desktop = desktop().snapshot();
        Self {
            connected: desktop.connected,
            epoch: desktop.epoch,
            windows_epoch: desktop.windows_epoch,
            observer: crate::events::active_primed_observer_generation(pid as u32),
        }
    }
}

/// An answer the gate gave while its window was still being looked up.
pub(crate) struct Early {
    started: Instant,
    deadline: Instant,
    stamp: Stamp,
    answer: Result<Admitted, Refused>,
    ran: Ran,
}

impl Early {
    /// The answer, when nothing changed since its facts were read. A gate that ran out of time
    /// keeps its refusal.
    fn still(
        self,
        now: Stamp,
        window: Option<&WindowDescription>,
    ) -> Option<(Result<Admitted, Refused>, Ran)> {
        let unchanged = now.connected && now == self.stamp;
        let counts = match &self.answer {
            Ok(admitted) => unchanged && window.is_some() && admitted.window.as_ref() == window,
            Err(refused) => unchanged || refused.facts.is_none(),
        };
        counts.then_some((self.answer, self.ran))
    }

    fn zero_budget_stalled(&self) -> Stalled {
        zero_budget_stalled(
            self.ran.saw_unresponsive,
            self.ran.ax_timed_out,
            self.ran.lock_timed_out,
        )
    }
}

fn zero_budget_stalled(
    saw_unresponsive: bool,
    ax_timed_out: bool,
    lock_timed_out: bool,
) -> Stalled {
    if saw_unresponsive || ax_timed_out {
        Stalled::App
    } else if lock_timed_out {
        Stalled::LockProbe
    } else {
        Stalled::WindowServer
    }
}

/// What the gate was waiting for when its time was over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stalled {
    Init,
    App,
    LockProbe,
    WindowServer,
    /// The Open/Save panel-service check did not answer in time.
    PanelService,
    /// The worker panicked.
    Worker,
}

impl Stalled {
    pub(super) fn at_phase(phase: u8) -> Self {
        match phase {
            GATE_PHASE_AX => Self::App,
            GATE_PHASE_WINDOWSERVER => Self::WindowServer,
            GATE_PHASE_SESSION_LOCK => Self::LockProbe,
            GATE_PHASE_PANEL_SERVICE => Self::PanelService,
            GATE_PHASE_INIT => Self::Init,
            _ => Self::WindowServer,
        }
    }

    fn at(probe: &Probe) -> Self {
        let phase = probe.phase.load(Ordering::Acquire);
        if phase == GATE_PHASE_INIT && probe.unresponsive.load(Ordering::Acquire) {
            return Self::App;
        }
        Self::at_phase(phase)
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Init => "hard_timeout_init",
            Self::App => "hard_timeout_ax",
            Self::LockProbe => "hard_timeout_lock",
            Self::WindowServer | Self::Worker => "hard_timeout_ws",
            Self::PanelService => "hard_timeout_panel",
        }
    }
}

/// Tells the worker that nobody waits for it any more.
struct CancelOnDrop(Arc<Probe>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel.store(true, Ordering::Release);
    }
}

/// Run the blocking `work` for at most `limit`, returning the `Probe` on
/// timeout or panic so callers preserve recorded counters. A caller that gives
/// up earlier stops the worker as well.
pub(super) async fn within_probe<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce(&Arc<Probe>) -> T + Send + 'static,
) -> Result<T, (Stalled, Arc<Probe>)> {
    let probe = Arc::<Probe>::default();
    let waiting = CancelOnDrop(Arc::clone(&probe));
    // Run on raw `tokio::task::spawn_blocking` so an abandoned read-only gate
    // worker does not hold `DesktopLease`/`WindowLease` past the hard deadline.
    // Callers that may emit input or take activation leases propagate
    // `Dispatch::current()` explicitly inside `work`.
    let worker = tokio::task::spawn_blocking(move || work(&probe));
    match tokio::time::timeout(limit, worker).await {
        Ok(done) => done.map_err(|_| (Stalled::Worker, Arc::clone(&waiting.0))),
        Err(_) => Err((Stalled::at(&waiting.0), Arc::clone(&waiting.0))),
    }
}

/// Run the blocking `work` for at most `limit`. A caller that gives up earlier
/// stops it as well.
pub(super) async fn within<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce(&Arc<Probe>) -> T + Send + 'static,
) -> Result<T, Stalled> {
    within_probe(limit, work)
        .await
        .map_err(|(stalled, _)| stalled)
}

/// The exact-target decision with its own code.
pub(crate) fn gate_refusal(pid: i32, window_id: u32, mut refusal: BackgroundRefusal) -> Refusal {
    let foreground = refusal.advice == Some("foreground");
    refusal.advice = None;
    let refused = if refusal.code == WINDOWSERVER_BUSY {
        Refusal::new(RefusalCode::FacilityUnavailable, refusal.reason).reason(WINDOWSERVER_BUSY)
    } else {
        Refusal::gate(&refusal)
    };
    let refused = refused.target(pid as u32, u64::from(window_id));
    if foreground {
        refused.escalate(EscalationKind::RetryWithForegroundDelivery)
    } else {
        refused
    }
}

/// [`Asked::admit`] for an action that needs nothing the gate read.
pub(crate) async fn admit_background(
    pid: i32,
    window_id: u32,
    element: Option<usize>,
    action: BackgroundAction,
) -> Result<(), Refusal> {
    let asked = Asked::new(pid, window_id, action);
    asked.admit(element, None).await.map(drop)
}

pub(crate) const WINDOWSERVER_BUSY: &str = "windowserver_busy";

/// Convert a [`Stalled`] bounded worker failure into the gate's typed refusal.
pub(super) fn stalled_refusal(pid: i32, window_id: u32, stalled: Stalled) -> Refusal {
    gate_refusal(pid, window_id, timed_out(stalled))
}

const INIT_TIMEOUT_DETAIL: &str = "background gate startup did not finish in time";
const APP_TIMEOUT_DETAIL: &str = "the app did not answer the accessibility check in time";
const LOCK_PROBE_TIMEOUT_DETAIL: &str =
    "the session did not say in time whether the screen is locked";
const WINDOWSERVER_TIMEOUT_DETAIL: &str = "WindowServer did not describe the window in time";
const PANEL_SERVICE_TIMEOUT_DETAIL: &str =
    "the Open/Save panel service check did not finish in time";
const WORKER_TIMEOUT_DETAIL: &str = "the background check ended early";

/// Stable stop label for a refusal, used to log even sub-second refusals on stderr.
pub(super) fn refusal_stop(refusal: &Refusal) -> &'static str {
    let Some(fault) = refusal.fault() else {
        return "stale_observation";
    };
    match fault.reason {
        Some(WINDOWSERVER_BUSY) => match fault.detail.as_ref() {
            PANEL_SERVICE_TIMEOUT_DETAIL => Stalled::PanelService.label(),
            INIT_TIMEOUT_DETAIL => Stalled::Init.label(),
            LOCK_PROBE_TIMEOUT_DETAIL => Stalled::LockProbe.label(),
            WINDOWSERVER_TIMEOUT_DETAIL | WORKER_TIMEOUT_DETAIL => Stalled::WindowServer.label(),
            _ => WINDOWSERVER_BUSY,
        },
        Some(refusal_codes::APP_UNRESPONSIVE) if fault.detail.as_ref() == APP_TIMEOUT_DETAIL => {
            Stalled::App.label()
        }
        Some(reason) => reason,
        None => fault.code.as_str(),
    }
}

/// Fail-closed refusal when a pixel-frame lookup reaches the gate's hard
/// deadline or gives up on WindowServer by itself. The window's `pid` may be
/// unknown.
pub(crate) fn windowserver_timeout_refusal(pid: impl Into<Option<i32>>, window_id: u32) -> Refusal {
    px_frame_timeout_refusal(pid, window_id, Stalled::WindowServer)
}

/// Fail-closed refusal for a timed-out pixel-frame lookup, attributed to the
/// specific [`Stalled`] stage that did not answer.
pub(super) fn px_frame_timeout_refusal(
    pid: impl Into<Option<i32>>,
    window_id: u32,
    stalled: Stalled,
) -> Refusal {
    let pid = pid.into();
    tracing::warn!(
        pid,
        window_id,
        stop = stalled.label(),
        "window frame lookup timed out"
    );
    gate_refusal(pid.unwrap_or_default(), window_id, timed_out(stalled))
        .target(pid.map(|pid| pid as u32), u64::from(window_id))
}

/// Facts that never came prove nothing about the window, so nothing is advised.
fn timed_out(stalled: Stalled) -> BackgroundRefusal {
    let (code, reason) = match stalled {
        Stalled::Init => (WINDOWSERVER_BUSY, INIT_TIMEOUT_DETAIL),
        Stalled::App => (refusal_codes::APP_UNRESPONSIVE, APP_TIMEOUT_DETAIL),
        Stalled::LockProbe => (WINDOWSERVER_BUSY, LOCK_PROBE_TIMEOUT_DETAIL),
        Stalled::WindowServer => (WINDOWSERVER_BUSY, WINDOWSERVER_TIMEOUT_DETAIL),
        Stalled::PanelService => (WINDOWSERVER_BUSY, PANEL_SERVICE_TIMEOUT_DETAIL),
        Stalled::Worker => (WINDOWSERVER_BUSY, WORKER_TIMEOUT_DETAIL),
    };
    BackgroundRefusal {
        code,
        reason: reason.into(),
        advice: None,
    }
}

/// [`decide_background_input`], which for an element of an open menu that names no window says so
/// and recommends the foreground. Admission is unchanged.
fn decide_with_open_menu(
    target: ExactWindowTarget,
    facts: &BackgroundTargetFacts,
    action: BackgroundAction,
    menu_open: bool,
) -> BackgroundInputDecision {
    match decide_background_input(target, facts, action) {
        BackgroundInputDecision::Refuse(mut refusal)
            if menu_open && refusal.code == refusal_codes::ELEMENT_OUTSIDE_TARGET_WINDOW =>
        {
            refusal.reason.push_str(
                ". It is an item of a menu that names no window, and a menu of this app is \
                 still on screen",
            );
            refusal.advice = Some("foreground");
            BackgroundInputDecision::Refuse(refusal)
        }
        decision => decision,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::fixture;
    use cua_driver_core::background_input::WindowServerOwnership;

    fn asked(action: BackgroundAction) -> Asked {
        Asked::new(42, 7, action)
    }

    fn facts(element: ElementAncestry, screen_locked: bool) -> BackgroundTargetFacts {
        BackgroundTargetFacts {
            window_server: WindowServerOwnership::SamePid,
            ax_window_present: true,
            target_minimized: Some(false),
            app_hidden: Some(false),
            element,
            screen_locked,
            ..facts::nothing_known(false)
        }
    }

    fn refused(decision: BackgroundInputDecision) -> BackgroundRefusal {
        match decision {
            BackgroundInputDecision::Refuse(refusal) => refusal,
            BackgroundInputDecision::Execute { .. } => panic!("must refuse"),
        }
    }

    fn window(x: f64) -> WindowDescription {
        fixture(7, 42, 0, [x, 0.0, 100.0, 100.0])
    }

    const STAMP: Stamp = Stamp {
        connected: true,
        epoch: 3,
        windows_epoch: 2,
        observer: Some(1),
    };

    fn early(answer: Result<Admitted, Refused>) -> Early {
        let now = Instant::now();
        Early {
            started: now,
            deadline: now + HARD_DEADLINE,
            stamp: STAMP,
            answer,
            ran: Ran::default(),
        }
    }

    fn admitted() -> Early {
        early(Ok(Admitted {
            under_lock: false,
            retried: false,
            window: Some(window(0.0)),
            focused_window: None,
            ax_target_exact: false,
            epoch: STAMP.epoch,
            windows_epoch: STAMP.windows_epoch,
            facts: facts(ElementAncestry::NotAddressed, false),
        }))
    }

    fn refusal(facts: Option<BackgroundTargetFacts>) -> Early {
        early(Err(Refused {
            refusal: gate_refusal(42, 7, timed_out(Stalled::App)),
            facts,
        }))
    }

    /// Neither half ends before the other one has begun, so one after the
    /// other never ends.
    #[tokio::test]
    async fn the_gate_runs_while_the_window_is_looked_up() {
        let both = tokio::sync::Barrier::new(2);
        let lookup = async {
            both.wait().await;
            Ok("window")
        };
        let gate = async {
            both.wait().await;
            admitted()
        };
        let now = Instant::now();
        let overlapped = tokio::time::timeout(
            HARD_DEADLINE,
            asked(BackgroundAction::WindowPointer).together_bounded(
                lookup,
                gate,
                now + HARD_DEADLINE,
                now,
            ),
        );
        let done = overlapped.await.expect("the two never overlapped").unwrap();
        assert_eq!(done.0, "window");
        assert!(done.1.answer.is_ok());
    }

    #[tokio::test]
    async fn a_failed_lookup_does_not_wait_for_the_gate() {
        let now = Instant::now();
        let lookup = async { Err::<(), _>(crate::windows::gone(7)) };
        let refused = asked(BackgroundAction::WindowPointer)
            .together_bounded(
                lookup,
                std::future::pending::<Early>(),
                now + HARD_DEADLINE,
                now,
            )
            .await;
        assert_eq!(refused.err().unwrap().code(), "window_not_found");
    }

    #[tokio::test]
    async fn a_terminal_gate_refusal_short_circuits_pending_lookup() {
        struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for DropSignal {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }

        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel::<()>();
        let lookup = async move {
            let _drop = DropSignal(Some(dropped_tx));
            std::future::pending::<Result<(), Refusal>>().await
        };
        let gate = async { refusal(None) };
        let now = Instant::now();
        let err = tokio::time::timeout(
            Duration::from_secs(1),
            asked(BackgroundAction::WindowPointer).together_bounded(
                lookup,
                gate,
                now + HARD_DEADLINE,
                now,
            ),
        )
        .await
        .expect("terminal gate refusal must not wait for pending lookup")
        .err()
        .expect("must return gate refusal");
        assert_eq!(err.code(), "app_unresponsive");
        assert_eq!(
            err.fault().unwrap().effect,
            cua_driver_core::os::Effect::Refused
        );
        tokio::time::timeout(Duration::from_secs(1), dropped_rx)
            .await
            .expect("pending lookup must be dropped immediately")
            .unwrap();
    }

    #[tokio::test]
    async fn a_fact_bearing_gate_refusal_preserves_window_not_found_within_deadline() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let lookup = async move {
            let _ = rx.await;
            Err::<(), _>(crate::windows::gone(7))
        };
        let gate = async {
            let _ = tx.send(());
            refusal(Some(facts(ElementAncestry::NotAddressed, false)))
        };
        let now = Instant::now();
        let err = asked(BackgroundAction::WindowPointer)
            .together_bounded(lookup, gate, now + HARD_DEADLINE, now)
            .await
            .err()
            .expect("must refuse");
        assert_eq!(err.code(), "window_not_found");
    }

    #[tokio::test]
    async fn a_pending_lookup_times_out_at_deadline_and_cancels_gate() {
        let probe = Arc::<Probe>::default();
        let probe_gate = Arc::clone(&probe);
        let gate = async move {
            let _guard = CancelOnDrop(probe_gate);
            std::future::pending::<Early>().await
        };
        let now = Instant::now();
        let started = Instant::now();
        let err = tokio::time::timeout(
            Duration::from_secs(2),
            asked(BackgroundAction::WindowPointer).together_bounded(
                std::future::pending::<Result<(), Refusal>>(),
                gate,
                now + Duration::from_millis(60),
                now,
            ),
        )
        .await
        .expect("pending lookup must time out at deadline")
        .err()
        .expect("must refuse fail-closed");
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(
            probe.cancelled(),
            "gate cancel flag must flip on lookup timeout"
        );
        let fault = err.fault().unwrap();
        assert_eq!(fault.code, RefusalCode::FacilityUnavailable);
        assert_eq!(fault.reason, Some(WINDOWSERVER_BUSY));
        assert_eq!(fault.effect, cua_driver_core::os::Effect::Refused);
    }

    #[tokio::test]
    async fn stale_early_answer_respects_remaining_budget_and_short_circuits_when_exhausted() {
        use std::cell::Cell;

        let now = Instant::now();
        let stale_stamp = Stamp { epoch: 99, ..STAMP };
        let here = window(0.0);

        for (ran, expected_code, expected_reason) in [
            (
                Ran {
                    gathers: 1,
                    ax_ms: 4990,
                    lock_ms: 12,
                    wall_ms: 5500,
                    saw_unresponsive: true,
                    ax_timed_out: false,
                    lock_timed_out: false,
                },
                RefusalCode::AppUnresponsive,
                Some(refusal_codes::APP_UNRESPONSIVE),
            ),
            (
                Ran {
                    gathers: 1,
                    ax_ms: 4990,
                    lock_ms: 10,
                    wall_ms: 5000,
                    saw_unresponsive: false,
                    ax_timed_out: true,
                    lock_timed_out: false,
                },
                RefusalCode::AppUnresponsive,
                Some(refusal_codes::APP_UNRESPONSIVE),
            ),
            (
                Ran {
                    gathers: 1,
                    ax_ms: 5,
                    lock_ms: 5000,
                    wall_ms: 5500,
                    saw_unresponsive: false,
                    ax_timed_out: false,
                    lock_timed_out: true,
                },
                RefusalCode::FacilityUnavailable,
                Some(WINDOWSERVER_BUSY),
            ),
            (
                Ran {
                    gathers: 1,
                    ax_ms: 2,
                    lock_ms: 1,
                    wall_ms: 5100,
                    saw_unresponsive: false,
                    ax_timed_out: false,
                    lock_timed_out: false,
                },
                RefusalCode::FacilityUnavailable,
                Some(WINDOWSERVER_BUSY),
            ),
        ] {
            let early = Early {
                started: now - COOPERATIVE_BUDGET,
                deadline: now + Duration::from_millis(400),
                ran,
                ..admitted()
            };
            let (res, timed) = asked(BackgroundAction::WindowPointer)
                .resolve_early_or_admit(Some(early), stale_stamp, Some(&here), now, |_, _| async {
                    panic!("readmit must not run when cooperative/hard budget is exhausted")
                })
                .await;
            let refused = res.err().unwrap().refusal;
            let fault = refused.fault().unwrap();
            assert_eq!(fault.code, expected_code);
            assert_eq!(fault.reason, expected_reason);
            assert_eq!(fault.effect, cua_driver_core::os::Effect::Refused);
            assert_eq!(timed.gathers, ran.gathers);
            assert_eq!(timed.ax_ms, ran.ax_ms);
            assert_eq!(timed.lock_ms, ran.lock_ms);
        }

        // Remaining budget passes the anchored remaining hard limit and original start.
        let started = now - Duration::from_secs(2);
        let early = Early {
            started,
            deadline: started + HARD_DEADLINE,
            ran: Ran {
                wall_ms: 25,
                ..Ran::default()
            },
            ..admitted()
        };
        let seen_args = Cell::new(None);
        let (res, timed) = asked(BackgroundAction::WindowPointer)
            .resolve_early_or_admit(
                Some(early),
                stale_stamp,
                Some(&here),
                now,
                |limit, anchor| {
                    seen_args.set(Some((limit, anchor)));
                    async move {
                        let ok = admitted().answer;
                        (
                            ok,
                            Ran {
                                gathers: 1,
                                wall_ms: 10,
                                ..Ran::default()
                            },
                        )
                    }
                },
            )
            .await;
        assert!(res.is_ok());
        assert_eq!(
            seen_args.get(),
            Some((HARD_DEADLINE - Duration::from_secs(2), started))
        );
        assert_eq!(timed.wall_ms, 35);
    }

    #[test]
    fn an_early_answer_counts_only_while_nothing_changed() {
        let here = window(0.0);
        assert!(admitted().still(STAMP, Some(&here)).is_some());
        assert!(admitted().still(STAMP, Some(&window(5.0))).is_none());
        assert!(admitted().still(STAMP, None).is_none());
        let known = Some(facts(ElementAncestry::NotAddressed, false));
        assert!(refusal(known.clone()).still(STAMP, Some(&here)).is_some());
        for now in [
            Stamp { epoch: 4, ..STAMP },
            Stamp {
                windows_epoch: 3,
                ..STAMP
            },
            Stamp {
                observer: Some(2),
                ..STAMP
            },
            Stamp {
                observer: None,
                ..STAMP
            },
            Stamp {
                connected: false,
                ..STAMP
            },
        ] {
            assert!(admitted().still(now, Some(&here)).is_none(), "{now:?}");
            let stale = refusal(known.clone()).still(now, Some(&here));
            assert!(stale.is_none(), "{now:?}");
            // A gate without facts ran out of time, and is not run twice.
            assert!(refusal(None).still(now, Some(&here)).is_some());
        }
        // Without a feed nothing says that nothing changed.
        let deaf = Stamp {
            connected: false,
            ..STAMP
        };
        let unfed = Early {
            stamp: deaf,
            ..admitted()
        };
        assert!(unfed.still(deaf, Some(&here)).is_none());
    }

    #[test]
    fn an_open_menu_that_names_no_window_recommends_the_foreground() {
        let unproven = facts(ElementAncestry::Unproven, false);
        let judged = |menu_open| {
            let asked = asked(BackgroundAction::AxSemantic);
            refused(asked.judge(&unproven, &Probe::default(), || menu_open))
        };
        let open = judged(true);
        assert_eq!(open.code, refusal_codes::ELEMENT_OUTSIDE_TARGET_WINDOW);
        assert_eq!(judged(false).advice, Some("get_window_state"));
        let refusal = gate_refusal(42, 7, open);
        let fault = refusal.fault().unwrap();
        assert_eq!(fault.code, RefusalCode::BackgroundUnavailable);
        assert!(fault.detail.ends_with("still on screen"));
        assert_eq!(
            fault.escalation,
            Some(EscalationKind::RetryWithForegroundDelivery)
        );
    }

    /// An item of a menu the target window lists takes its own press and no
    /// other input, and only in a window of the addressed app.
    #[test]
    fn a_menu_listed_by_the_window_takes_only_an_accessibility_action() {
        let listed = facts(ElementAncestry::ProvenSemanticOnly, false);
        let judge = |facts: &BackgroundTargetFacts, action| {
            asked(action).judge(facts, &Probe::default(), || false)
        };
        assert!(judge(&listed, BackgroundAction::AxSemantic).is_execute());
        for action in [
            BackgroundAction::WindowPointer,
            BackgroundAction::GenericKey,
            BackgroundAction::InsertText,
        ] {
            let code = refused(judge(&listed, action)).code;
            assert_eq!(code, refusal_codes::ELEMENT_OUTSIDE_TARGET_WINDOW);
        }
        let foreign = BackgroundTargetFacts {
            window_server: WindowServerOwnership::ForeignPid { owner_pid: 9 },
            ..listed
        };
        let code = refused(judge(&foreign, BackgroundAction::AxSemantic)).code;
        assert_eq!(code, refusal_codes::OWNER_PID_MISMATCH);
        let sibling = facts(ElementAncestry::OutsideTargetWindow, false);
        let code = refused(judge(&sibling, BackgroundAction::AxSemantic)).code;
        assert_eq!(code, refusal_codes::ELEMENT_OUTSIDE_TARGET_WINDOW);
    }

    /// Facts that ran out of time never blame the window, never advise the
    /// foreground, and start no further read. A known lock stays the reason.
    #[test]
    fn an_incomplete_gather_refuses_without_advice() {
        let no_menu = || -> bool { panic!("a menu read after a timeout") };
        let judge = |locked: bool, lock_timed_out: bool, ax_timed_out: bool| {
            let probe = Probe::default();
            probe.incomplete(lock_timed_out, ax_timed_out);
            let facts = BackgroundTargetFacts {
                ax_window_present: false,
                ..facts(ElementAncestry::Unproven, locked)
            };
            let refusal =
                refused(asked(BackgroundAction::AxSemantic).judge(&facts, &probe, no_menu));
            assert_eq!(refusal.advice, None);
            (refusal.code, probe.label(&facts))
        };
        let app = refusal_codes::APP_UNRESPONSIVE;
        assert_eq!(judge(false, false, true), (app, Some("ax_timeout")));
        let locked = refusal_codes::SCREEN_LOCKED;
        assert_eq!(judge(true, false, true), (locked, None));
        let busy = WINDOWSERVER_BUSY;
        assert_eq!(judge(false, true, false), (busy, Some("hard_timeout_lock")));
    }

    #[tokio::test]
    async fn a_stalled_gate_says_what_did_not_answer() {
        for (phase, code, label, reason) in [
            (
                GATE_PHASE_AX,
                "app_unresponsive",
                "hard_timeout_ax",
                refusal_codes::APP_UNRESPONSIVE,
            ),
            (
                GATE_PHASE_SESSION_LOCK,
                "facility_unavailable",
                "hard_timeout_lock",
                WINDOWSERVER_BUSY,
            ),
            (
                GATE_PHASE_INIT,
                "facility_unavailable",
                "hard_timeout_init",
                WINDOWSERVER_BUSY,
            ),
            (
                GATE_PHASE_WINDOWSERVER,
                "facility_unavailable",
                "hard_timeout_ws",
                WINDOWSERVER_BUSY,
            ),
        ] {
            let stalled = within(Duration::from_millis(20), move |probe: &Arc<Probe>| {
                probe.phase.store(phase, Ordering::Release);
                // Ends as soon as nobody waits any more.
                while !probe.cancelled() {
                    std::thread::yield_now();
                }
            });
            let stalled = stalled.await.unwrap_err();
            assert_eq!(stalled.label(), label);
            let refusal = gate_refusal(42, 7, timed_out(stalled));
            assert_eq!(refusal.code(), code);
            assert_eq!(refusal.fault().unwrap().reason, Some(reason));
            if phase == GATE_PHASE_INIT {
                assert!(refusal
                    .fault()
                    .unwrap()
                    .detail
                    .contains("background gate startup"));
            }
        }
        let probe = Probe::default();
        probe.phase.store(GATE_PHASE_INIT, Ordering::Release);
        probe.unresponsive.store(true, Ordering::Release);
        assert_eq!(Stalled::at(&probe), Stalled::App);
        assert_eq!(Stalled::at(&probe).label(), "hard_timeout_ax");
        let crashed: Result<(), _> = within(HARD_DEADLINE, |_| panic!("the worker failed")).await;
        assert_eq!(crashed, Err(Stalled::Worker));
    }

    #[test]
    fn speculative_click_accepted_requires_ax_half_point_frame_and_matching_fences() {
        use crate::ax::exact_target::AxBackgroundFacts;
        let target = ExactWindowTarget {
            pid: 42,
            window_id: 7,
        };
        let desc = fixture(7, 42, 0, [10.0, 20.0, 400.0, 300.0]);
        let before = DesktopSnapshot {
            connected: true,
            epoch: 3,
            windows_epoch: 5,
            ..DesktopSnapshot::default()
        };
        let base = || AxGatherOutcome {
            ax: AxBackgroundFacts {
                ax_window_present: true,
                target_minimized: Some(false),
                app_hidden: Some(false),
                competing_keyboard_destinations: 0,
                element: ElementAncestry::NotAddressed,
                screen_locked: false,
                locked_on_screen_siblings: None,
                app_unresponsive: false,
            },
            focused_window: None,
            ax_target_exact: true,
            target_frame: Some([10.4, 19.6, 400.5, 299.5]),
            ipc_stop: None,
            lock_probe_timed_out: false,
            ax_ms: 1,
            lock_ms: 0,
        };
        assert!(speculative_click_accepted(
            target,
            &desc,
            &base(),
            &before,
            &before,
            9,
            Some(9),
            (1, 2),
            (1, 2),
        ));
        // Frame drifted beyond 0.5 pt -> rejected.
        let mut drifted = base();
        drifted.target_frame = Some([10.6, 20.0, 400.0, 300.0]);
        assert!(!speculative_click_accepted(
            target,
            &desc,
            &drifted,
            &before,
            &before,
            9,
            Some(9),
            (1, 2),
            (1, 2),
        ));
        // Non-exact AX target -> rejected.
        let mut inexact = base();
        inexact.ax_target_exact = false;
        assert!(!speculative_click_accepted(
            target,
            &desc,
            &inexact,
            &before,
            &before,
            9,
            Some(9),
            (1, 2),
            (1, 2),
        ));
        // Epoch, observer generation, or cache token mismatch -> rejected.
        let after_epoch = DesktopSnapshot { epoch: 4, ..before };
        assert!(!speculative_click_accepted(
            target,
            &desc,
            &base(),
            &before,
            &after_epoch,
            9,
            Some(9),
            (1, 2),
            (1, 2),
        ));
        assert!(!speculative_click_accepted(
            target,
            &desc,
            &base(),
            &before,
            &before,
            9,
            Some(10),
            (1, 2),
            (1, 2),
        ));
        assert!(!speculative_click_accepted(
            target,
            &desc,
            &base(),
            &before,
            &before,
            9,
            Some(9),
            (1, 2),
            (1, 3),
        ));
    }

    #[tokio::test]
    async fn an_expired_budget_anchor_refuses_without_spawning_a_gather() {
        let mut snapshot = ActionWindowSnapshot::default();
        let mut steps = Steps::start("press_key", (42, Some(7)), false);
        let expired = Instant::now() - HARD_DEADLINE - Duration::from_millis(1);
        let err = asked(BackgroundAction::GenericKey)
            .admit_from_with_budget(&mut snapshot, None, expired, &mut steps)
            .await
            .expect_err("must refuse expired anchor");
        let fault = err.fault().expect("must be fault");
        assert_eq!(fault.code, RefusalCode::FacilityUnavailable);
        assert_eq!(fault.reason, Some(WINDOWSERVER_BUSY));
        assert!(fault.escalation.is_none());
    }

    #[tokio::test]
    async fn speculative_pixel_click_short_circuits_when_budget_exhausted() {
        let desc = fixture(7, 42, 0, [10.0, 20.0, 400.0, 300.0]);
        let snap = DesktopSnapshot {
            connected: true,
            epoch: 3,
            windows_epoch: 5,
            ..DesktopSnapshot::default()
        };
        for elapsed in [COOPERATIVE_BUDGET, HARD_DEADLINE] {
            let started = Instant::now() - elapsed;
            let outcome = asked(BackgroundAction::WindowPointer)
                .admit_speculative_pixel_click(desc.clone(), snap, 9, (1, 2), started)
                .await;
            let SpeculativeClickOutcome::TimedOut(timeout) = outcome else {
                panic!("exhausted speculative click must fail closed with TimedOut");
            };
            let fault = timeout.refusal.fault().unwrap();
            assert_eq!(fault.code, RefusalCode::FacilityUnavailable);
            assert_eq!(fault.reason, Some(WINDOWSERVER_BUSY));
            assert_eq!(fault.effect, cua_driver_core::os::Effect::Refused);
            assert_eq!(timeout.stop, "hard_timeout_ws");
            assert_eq!(timeout.gathers, 0);
        }
    }

    #[test]
    fn stalled_at_does_not_let_prior_unresponsive_mask_active_windowserver_or_lock_phase() {
        let probe = Probe::default();
        probe.unresponsive.store(true, Ordering::Release);

        probe
            .phase
            .store(GATE_PHASE_WINDOWSERVER, Ordering::Release);
        assert_eq!(Stalled::at(&probe), Stalled::WindowServer);

        probe
            .phase
            .store(GATE_PHASE_SESSION_LOCK, Ordering::Release);
        assert_eq!(Stalled::at(&probe), Stalled::LockProbe);

        probe.phase.store(GATE_PHASE_AX, Ordering::Release);
        assert_eq!(Stalled::at(&probe), Stalled::App);

        probe.phase.store(GATE_PHASE_INIT, Ordering::Release);
        assert_eq!(Stalled::at(&probe), Stalled::App);
    }

    #[tokio::test]
    async fn within_probe_preserves_counters_on_hard_timeout() {
        let (stalled, probe) = within_probe(Duration::from_millis(20), |probe: &Arc<Probe>| {
            probe.record_gather();
            probe.add_ax_ms(321);
            probe.add_lock_ms(45);
            probe
                .phase
                .store(GATE_PHASE_WINDOWSERVER, Ordering::Release);
            while !probe.cancelled() {
                std::thread::yield_now();
            }
        })
        .await
        .expect_err("must time out");
        assert_eq!(stalled, Stalled::WindowServer);
        let ran = Ran::from_probe(&probe);
        assert_eq!(ran.gathers, 1);
        assert_eq!(ran.ax_ms, 321);
        assert_eq!(ran.lock_ms, 45);
    }

    #[test]
    fn judge_reports_windowserver_timeout_and_retry_policy_reserves_min_slice() {
        let probe = Probe::default();
        probe.set_ws_timed_out(true);
        let missing = BackgroundTargetFacts {
            window_server: cua_driver_core::background_input::WindowServerOwnership::NotFound,
            ax_window_present: false,
            ..facts(ElementAncestry::NotAddressed, false)
        };
        let decision = asked(BackgroundAction::WindowPointer)
            .judge(&missing, &probe, || panic!("must not check menu"));
        let refusal = refused(decision);
        assert_eq!(refusal.code, WINDOWSERVER_BUSY);
        assert_eq!(probe.label(&missing), Some("hard_timeout_ws"));
        assert_eq!(
            gate_retry_policy().unresponsive_budget,
            Duration::from_millis(4_500)
        );

        // When both AX and WS timed out, AX precedence wins (AX ran first on speculative path).
        let both = Probe::default();
        both.set_ws_timed_out(true);
        both.incomplete(false, true);
        let both_refusal =
            refused(
                asked(BackgroundAction::GenericKey).judge(&missing, &both, || panic!("no menu")),
            );
        assert_eq!(both_refusal.code, refusal_codes::APP_UNRESPONSIVE);
        assert_eq!(both.label(&missing), Some("ax_timeout"));

        // When screen is locked and WS timed out (window is None), report windowserver_busy
        // instead of window_not_found.
        let locked_missing = BackgroundTargetFacts {
            screen_locked: true,
            ..missing
        };
        let locked_refusal = refused(asked(BackgroundAction::GenericKey).judge(
            &locked_missing,
            &probe,
            || panic!("no menu"),
        ));
        assert_eq!(locked_refusal.code, WINDOWSERVER_BUSY);
        assert_eq!(probe.label(&locked_missing), Some("hard_timeout_ws"));
    }

    #[tokio::test]
    async fn panel_service_timeout_emits_hard_timeout_panel_not_windowserver_label() {
        assert_eq!(Stalled::PanelService.label(), "hard_timeout_panel");
        assert_ne!(
            Stalled::PanelService.label(),
            Stalled::WindowServer.label(),
            "panel timeout must not reuse the WindowServer-describe label"
        );
        assert_eq!(
            Stalled::at_phase(GATE_PHASE_PANEL_SERVICE),
            Stalled::PanelService
        );

        let stalled = within(Duration::from_millis(20), |probe: &Arc<Probe>| {
            probe.unresponsive.store(true, Ordering::Release);
            probe
                .phase
                .store(GATE_PHASE_PANEL_SERVICE, Ordering::Release);
            while !probe.cancelled() {
                std::thread::yield_now();
            }
        })
        .await
        .expect_err("must time out in panel-service phase");
        assert_eq!(stalled, Stalled::PanelService);
        assert_eq!(stalled.label(), "hard_timeout_panel");

        let bg = timed_out(Stalled::PanelService);
        assert_eq!(bg.code, WINDOWSERVER_BUSY);
        assert!(bg.advice.is_none());
        assert_ne!(bg.reason, WINDOWSERVER_TIMEOUT_DETAIL);
        assert!(bg.reason.contains("Open/Save panel service"));

        let refusal = px_frame_timeout_refusal(42, 7, Stalled::PanelService);
        assert_eq!(refusal.code(), "facility_unavailable");
        assert_eq!(refusal.fault().unwrap().reason, Some(WINDOWSERVER_BUSY));
        assert_eq!(refusal_stop(&refusal), "hard_timeout_panel");
        assert!(!refusal
            .fault()
            .unwrap()
            .detail
            .contains("WindowServer did not describe the window in time"));
    }

    #[tokio::test]
    async fn within_probe_does_not_capture_dispatch_leases_for_read_only_gates() {
        use cua_driver_core::desktop_state::{Dispatch, DisplayFrameHandoff};
        let handoff = DisplayFrameHandoff {
            root: std::path::PathBuf::from("root"),
            path: std::path::PathBuf::from("root/frame.rgba"),
            info: None,
        };
        let seen = Dispatch::with_display_frame(handoff, async {
            within_probe(Duration::from_secs(1), |_| Dispatch::take_display_frame())
                .await
                .ok()
                .expect("worker finishes")
        })
        .await;
        assert!(
            seen.is_none(),
            "read-only gate workers must not retain caller Dispatch/lane leases past hard timeout"
        );
    }
}

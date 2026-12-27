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
            in_parentless_menu, AxGatherOutcome, AxWindowId, GATE_PHASE_AX,
            GATE_PHASE_SESSION_LOCK, GATE_PHASE_WINDOWSERVER,
        },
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
    os_backend::{Refusal, RefusalCode},
};
use facts::LiveFacts;
pub(super) use facts::Probe;
use std::{
    future::Future,
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};

/// The gather loop stops by itself within this time.
const COOPERATIVE_BUDGET: Duration = RetryPolicy::DEFAULT.unresponsive_budget;
/// The answer is a refusal when a stalled native call keeps it from stopping.
pub(super) const HARD_DEADLINE: Duration =
    COOPERATIVE_BUDGET.saturating_add(Duration::from_millis(500));

/// How one gate ran, for the log.
#[derive(Default)]
struct Ran {
    gathers: u64,
    ax_ms: u64,
    lock_ms: u64,
    /// All of it, waiting included.
    wall_ms: u64,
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

/// Result of [`Asked::admit_speculative_pixel_click`].
pub(crate) enum SpeculativeClickOutcome {
    Accepted(Box<SpeculativeClickHit>),
    Fallback,
    TimedOut(Refusal),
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
            .decide_within(element, window, Instant::now(), &Arc::default())
            .0;
        decided.map_err(Refused::refusal)
    }

    fn decide_within(
        self,
        element: Option<usize>,
        window: Option<WindowDescription>,
        started: Instant,
        probe: &Arc<Probe>,
    ) -> (Result<Admitted, Refused>, Ran) {
        let mut source = LiveFacts::new(self, element, window, started, Arc::clone(probe));
        let menu_open = || {
            element.is_some_and(|ptr| unsafe { in_parentless_menu(ptr as AXUIElementRef) })
                && crate::windows::menu_window_ids(self.pid).is_some_and(|ids| !ids.is_empty())
        };
        let (facts, decision, report) =
            decide_with_retry(&mut source, RetryPolicy::DEFAULT, |facts| {
                self.judge(facts, probe, menu_open)
            });
        if let Some(stop) = probe.label(&facts) {
            tracing::debug!(self.pid, self.window_id, stop, "the gate ran out of time");
        }
        let ran = Ran {
            gathers: report.gathers.into(),
            ax_ms: source.ax_ms,
            lock_ms: source.lock_ms,
            wall_ms: 0,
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
        self.admit_timed_from(element, window, None).await
    }

    async fn admit_timed_from(
        self,
        element: Option<usize>,
        window: Option<WindowDescription>,
        budget_anchor: Option<Instant>,
    ) -> (Result<Admitted, Refused>, Ran) {
        let call_started = Instant::now();
        let started = budget_anchor.unwrap_or(call_started);
        let limit = (started + HARD_DEADLINE).saturating_duration_since(call_started);
        if limit.is_zero() {
            let refused = Refused {
                refusal: self.refused(timed_out(Stalled::WindowServer)),
                facts: None,
            };
            return (Err(refused), Ran::default());
        }
        let element = element.map(|ptr| unsafe { RetainedElement::retain(ptr) });
        let decided = within(limit, move |probe| {
            let element = element.as_ref().map(RetainedElement::as_ptr);
            self.decide_within(element, window, started, probe)
        });
        let (answer, mut ran) = decided.await.unwrap_or_else(|stalled| {
            let stop = stalled.label();
            tracing::debug!(self.pid, self.window_id, stop, "the gate never answered");
            let refused = Refused {
                refusal: self.refused(timed_out(stalled)),
                facts: None,
            };
            (Err(refused), Ran::default())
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
    pub(crate) async fn admit_speculative_pixel_click(
        self,
        desc: WindowDescription,
        snap_before: DesktopSnapshot,
        obs_gen: u64,
        token: (u64, u64),
    ) -> SpeculativeClickOutcome {
        let started = Instant::now();
        let worker_desc = desc.clone();
        let ran = within(HARD_DEADLINE, move |probe| {
            if probe.cancelled() {
                return None;
            }
            probe
                .phase
                .store(GATE_PHASE_WINDOWSERVER, Ordering::Release);
            let frame_started = Instant::now();
            let (frame, source) = px_frame::try_resolve_frame_without_capture(&worker_desc)?;
            let frame_ms = frame_started.elapsed().as_millis() as u64;
            if probe.cancelled() {
                return None;
            }
            let coop_deadline = started + COOPERATIVE_BUDGET;
            if Instant::now() >= coop_deadline {
                return None;
            }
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
            if outcome.ax.app_unresponsive {
                probe.unresponsive.store(true, Ordering::Release);
            }
            let after = desktop().snapshot();
            let after_obs_gen = crate::events::active_geometry_observer_generation(self.pid as u32);
            let after_token = crate::windows::window_description_invalidation_token(self.window_id);
            Some((
                frame,
                source,
                frame_ms,
                outcome,
                after,
                after_obs_gen,
                after_token,
            ))
        })
        .await;
        let wall_ms = started.elapsed().as_millis() as u64;
        match ran {
            Ok(Some((frame, source, frame_ms, outcome, after, after_obs_gen, after_token)))
                if speculative_click_accepted(
                    self.target(),
                    &desc,
                    &outcome,
                    &snap_before,
                    &after,
                    obs_gen,
                    after_obs_gen,
                    token,
                    after_token,
                ) =>
            {
                let px_ms = frame_ms.min(wall_ms);
                let gate_ms = wall_ms.saturating_sub(px_ms);
                SpeculativeClickOutcome::Accepted(Box::new(SpeculativeClickHit {
                    frame,
                    source,
                    window: desc,
                    focused_window: outcome.focused_window,
                    px_ms,
                    gate_ms,
                    ax_ms: outcome.ax_ms,
                    lock_ms: outcome.lock_ms,
                }))
            }
            Ok(_) => SpeculativeClickOutcome::Fallback,
            Err(stalled) => {
                let stop = stalled.label();
                tracing::debug!(
                    self.pid,
                    self.window_id,
                    stop,
                    "the speculative gate never answered"
                );
                SpeculativeClickOutcome::TimedOut(self.refused(timed_out(stalled)))
            }
        }
    }

    /// The gate and the `lookup` of its window at the same time. The answer counts only through
    /// [`Self::admit_from`]. A failed lookup stops the gate.
    pub(crate) async fn beside<T>(
        self,
        lookup: impl Future<Output = Result<T, Refusal>>,
    ) -> Result<(T, Early), Refusal> {
        let gate = async {
            let stamp = Stamp::now(self.pid);
            let (answer, ran) = self.admit_timed(None, None).await;
            Early { stamp, answer, ran }
        };
        together(lookup, gate).await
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
        let early_ms = early.as_ref().map_or(0, |early| early.ran.wall_ms);
        let still = early.and_then(|early| early.still(Stamp::now(self.pid), window.as_ref()));
        let (admitted, timed) = match still {
            Some(answered) => answered,
            None => {
                let (answer, mut timed) =
                    self.admit_timed_from(element, window, budget_anchor).await;
                timed.wall_ms += early_ms;
                (answer, timed)
            }
        };
        for (step, value) in [
            ("aim_gate_ms", timed.wall_ms),
            ("aim_gate_ax_ms", timed.ax_ms),
            ("aim_gate_lock_ms", timed.lock_ms),
            ("aim_gate_gathers", timed.gathers),
        ] {
            steps.put(step, value);
        }
        let admitted = admitted.map_err(Refused::refusal)?;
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

/// Both at the same time; a failed lookup ends the wait for the gate.
async fn together<T, G>(
    lookup: impl Future<Output = Result<T, Refusal>>,
    gate: impl Future<Output = G>,
) -> Result<(T, G), Refusal> {
    tokio::try_join!(lookup, async { Ok(gate.await) })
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
}

/// What the gate was waiting for when its time was over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stalled {
    App,
    LockProbe,
    WindowServer,
    /// The worker panicked.
    Worker,
}

impl Stalled {
    fn at(probe: &Probe) -> Self {
        match probe.phase.load(Ordering::Acquire) {
            _ if probe.unresponsive.load(Ordering::Acquire) => Self::App,
            GATE_PHASE_AX => Self::App,
            GATE_PHASE_SESSION_LOCK => Self::LockProbe,
            _ => Self::WindowServer,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::App => "hard_timeout_ax",
            Self::LockProbe => "hard_timeout_lock",
            Self::WindowServer | Self::Worker => "hard_timeout_ws",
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

/// Run the blocking `work` for at most `limit`. A caller that gives up earlier
/// stops it as well.
pub(super) async fn within<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce(&Arc<Probe>) -> T + Send + 'static,
) -> Result<T, Stalled> {
    let probe = Arc::<Probe>::default();
    let waiting = CancelOnDrop(Arc::clone(&probe));
    let worker = tokio::task::spawn_blocking(move || work(&probe));
    match tokio::time::timeout(limit, worker).await {
        Ok(done) => done.map_err(|_| Stalled::Worker),
        Err(_) => Err(Stalled::at(&waiting.0)),
    }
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

/// Facts that never came prove nothing about the window, so nothing is advised.
fn timed_out(stalled: Stalled) -> BackgroundRefusal {
    let (code, reason) = match stalled {
        Stalled::App => (
            refusal_codes::APP_UNRESPONSIVE,
            "the app did not answer the accessibility check in time",
        ),
        Stalled::LockProbe => (
            WINDOWSERVER_BUSY,
            "the session did not say in time whether the screen is locked",
        ),
        Stalled::WindowServer => (
            WINDOWSERVER_BUSY,
            "WindowServer did not describe the window in time",
        ),
        Stalled::Worker => (WINDOWSERVER_BUSY, "the background check ended early"),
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
        Early {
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
            "gate"
        };
        let overlapped = tokio::time::timeout(HARD_DEADLINE, together(lookup, gate));
        let done = overlapped.await.expect("the two never overlapped");
        assert_eq!(done.unwrap(), ("window", "gate"));
    }

    #[tokio::test]
    async fn a_failed_lookup_does_not_wait_for_the_gate() {
        let lookup = async { Err::<(), _>(crate::windows::gone(7)) };
        let refused = together(lookup, std::future::pending::<()>()).await;
        assert_eq!(refused.unwrap_err().code(), "window_not_found");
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
        for (phase, code, label) in [
            (GATE_PHASE_AX, "app_unresponsive", "hard_timeout_ax"),
            (
                GATE_PHASE_SESSION_LOCK,
                "facility_unavailable",
                "hard_timeout_lock",
            ),
            (
                GATE_PHASE_WINDOWSERVER,
                "facility_unavailable",
                "hard_timeout_ws",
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
            assert_eq!(gate_refusal(42, 7, timed_out(stalled)).code(), code);
        }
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
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! May background input go to this exact window now? Native code gathers the
//! facts ([`facts`]) and core decides
//! ([`cua_driver_core::background_input`]). A refusal is made before anything
//! is sent.

mod facts;

use crate::{
    ax::{
        bindings::AXUIElementRef,
        exact_target::{in_parentless_menu, AxWindowId, GATE_PHASE_AX, GATE_PHASE_SESSION_LOCK},
        snapshot::RetainedElement,
    },
    windows::{ActionWindowSnapshot, WindowDescription},
};
use cua_driver_core::{
    background_input::{
        decide_background_input, decide_background_input_under_lock, decide_with_retry,
        refusal_codes, BackgroundAction, BackgroundInputDecision, BackgroundRefusal,
        BackgroundTargetFacts, ElementAncestry, ExactWindowTarget, RetryPolicy,
    },
    os_backend::{InputFault, Refusal},
};
use facts::{LiveFacts, Probe};
use std::{
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

/// The gather loop stops by itself within this time.
const COOPERATIVE_BUDGET: Duration = RetryPolicy::DEFAULT.unresponsive_budget;
/// The answer is a refusal when a stalled native call keeps it from stopping.
const HARD_DEADLINE: Duration = COOPERATIVE_BUDGET.saturating_add(Duration::from_millis(500));

/// How one gate ran, for the log.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GateTelemetry {
    pub(crate) gathers: u32,
    pub(crate) ax_ms: Option<u64>,
    pub(crate) lock_ms: Option<u64>,
    pub(crate) stop: Option<&'static str>,
}

/// An admitted background action, with what the gate read about its window.
pub(crate) struct Admitted {
    pub(crate) under_lock: bool,
    /// The gate paused and read the facts again.
    pub(crate) retried: bool,
    pub(crate) window: Option<WindowDescription>,
    pub(crate) focused_window: Option<AxWindowId>,
    /// The desktop's epochs right before the final gather.
    pub(crate) epoch: u64,
    pub(crate) windows_epoch: u64,
    pub(crate) facts: BackgroundTargetFacts,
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
}

impl Asked {
    pub(crate) fn new(pid: i32, window_id: u32, action: BackgroundAction) -> Self {
        Self {
            pid,
            window_id,
            action,
            locked_input: false,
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

    fn busy(self, reason: String) -> Refusal {
        InputFault::WindowServerBusy {
            pid: self.pid as u32,
            window: self.window_id.into(),
            reason,
        }
        .into()
    }

    /// Gather fresh facts and decide. Blocks; the caller retains `element`.
    /// `window` is a description the caller just fetched, reused by the first
    /// gather.
    pub(crate) fn decide(
        self,
        element: Option<usize>,
        window: Option<WindowDescription>,
    ) -> Result<Admitted, Refusal> {
        let decided = self.decide_within(element, window, &Arc::default()).0;
        decided.map_err(Refused::refusal)
    }

    fn decide_within(
        self,
        element: Option<usize>,
        window: Option<WindowDescription>,
        probe: &Arc<Probe>,
    ) -> (Result<Admitted, Refused>, GateTelemetry) {
        let mut source = LiveFacts::new(self, element, window, Arc::clone(probe));
        let menu_open = || {
            element.is_some_and(|ptr| unsafe { in_parentless_menu(ptr as AXUIElementRef) })
                && crate::windows::menu_window_ids(self.pid).is_some_and(|ids| !ids.is_empty())
        };
        let (facts, decision, report) =
            decide_with_retry(&mut source, RetryPolicy::DEFAULT, |facts| {
                self.judge(facts, probe, menu_open)
            });
        let telemetry = GateTelemetry {
            gathers: report.gathers,
            ax_ms: Some(source.ax_ms),
            lock_ms: Some(source.lock_ms),
            stop: probe.label(&facts),
        };
        let answer = match decision {
            BackgroundInputDecision::Execute { .. } => Ok(Admitted {
                under_lock: self.locked_input && facts.screen_locked,
                retried: report.gathers > 1,
                window: source.window.take(),
                focused_window: source.focused_window.take(),
                epoch: source.desktop.epoch,
                windows_epoch: source.desktop.windows_epoch,
                facts,
            }),
            BackgroundInputDecision::Refuse(refusal) => Err(Refused {
                refusal: self.refused(refusal),
                facts: Some(facts),
            }),
        };
        (answer, telemetry)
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
            return BackgroundInputDecision::Refuse(lock_probe_timed_out());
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
            return BackgroundInputDecision::Refuse(ax_timed_out(self.pid, self.window_id));
        }
        // Is a menu of the app still on screen, so that a refusal does not
        // leave it open silently? A blocked app answers none of these reads.
        let menu_open = facts.element == ElementAncestry::Unproven && answered && menu_open();
        decide_with_open_menu(target, facts, self.action, menu_open)
    }

    /// [`Self::decide`] off the async runtime, keeping the element alive.
    /// Bounded: the worker sees the end of the wait and stops at its next
    /// step, and never drops the element under a call in flight.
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
    ) -> (Result<Admitted, Refused>, GateTelemetry) {
        let element = element.map(|ptr| unsafe { RetainedElement::retain(ptr) });
        let decided = within(HARD_DEADLINE, move |probe| {
            let element = element.as_ref().map(RetainedElement::as_ptr);
            self.decide_within(element, window, probe)
        });
        decided.await.unwrap_or_else(|stalled| {
            let telemetry = GateTelemetry {
                stop: Some(stalled.label()),
                ..GateTelemetry::default()
            };
            let refused = Refused {
                refusal: self.stalled(stalled),
                facts: None,
            };
            (Err(refused), telemetry)
        })
    }

    /// The gate for a caller that already described the window through
    /// `snapshot`, which gets the facts the gate read. Returns whether the
    /// keys go out under a lock.
    pub(crate) async fn admit_from(
        self,
        snapshot: &mut ActionWindowSnapshot,
        element: Option<usize>,
        telemetry: &mut GateTelemetry,
    ) -> Result<bool, Refusal> {
        let window = snapshot.cached_window_description(self.window_id).cloned();
        let (admitted, timed) = self.admit_timed(element, window).await;
        *telemetry = timed;
        let admitted = admitted.map_err(Refused::refusal)?;
        if admitted.retried {
            snapshot.invalidate_after_mutation();
        }
        if let Some(window) = admitted.window {
            snapshot.seed_window_description(window);
        }
        snapshot.seed_focused_window(admitted.focused_window, admitted.epoch);
        Ok(admitted.under_lock)
    }

    fn stalled(self, stalled: Stalled) -> Refusal {
        let Self { pid, window_id, .. } = self;
        let limit = HARD_DEADLINE.as_secs_f64();
        let what = match stalled {
            Stalled::App => {
                return self.refused(BackgroundRefusal {
                    code: refusal_codes::APP_UNRESPONSIVE,
                    reason: format!(
                        "accessibility check for pid {pid} window {window_id} exceeded the \
                         {limit:.1} s background gate deadline; refusing fail-closed without \
                         sending input"
                    ),
                    advice: None,
                })
            }
            Stalled::LockProbe => "session lock-state probe",
            Stalled::WindowServer => "WindowServer lookup",
            Stalled::Worker => {
                return self.busy(format!(
                    "background gate worker for pid {pid} window {window_id} exited \
                     unexpectedly; refusing fail-closed without sending input"
                ))
            }
        };
        self.busy(format!(
            "{what} for pid {pid} window {window_id} exceeded the {limit:.1} s background gate \
             deadline; refusing fail-closed without sending input"
        ))
    }
}

/// What the gate was waiting for when its time was over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stalled {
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
async fn within<T: Send + 'static>(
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
pub(crate) fn gate_refusal(pid: i32, window_id: u32, refusal: BackgroundRefusal) -> Refusal {
    let (pid, window) = (pid as u32, u64::from(window_id));
    if refusal.code == WINDOWSERVER_BUSY {
        let reason = refusal.reason;
        return InputFault::WindowServerBusy {
            pid,
            window,
            reason,
        }
        .into();
    }
    InputFault::Gate {
        pid,
        window,
        refusal,
        key_window: None,
    }
    .into()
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

const WINDOWSERVER_BUSY: &str = "windowserver_busy";

fn lock_probe_timed_out() -> BackgroundRefusal {
    BackgroundRefusal {
        code: WINDOWSERVER_BUSY,
        reason: "could not verify screen lock state within the background gate budget; refusing \
                 fail-closed without sending input"
            .to_owned(),
        advice: None,
    }
}

fn ax_timed_out(pid: i32, window_id: u32) -> BackgroundRefusal {
    BackgroundRefusal {
        code: refusal_codes::APP_UNRESPONSIVE,
        reason: format!(
            "accessibility check for pid {pid} window {window_id} timed out within the background \
             gate budget; refusing fail-closed without sending input"
        ),
        advice: None,
    }
}

/// [`decide_background_input`], plus a note when `menu_open` (the addressed
/// item belongs to a menu that names no window, and a menu of the app is on
/// screen): an `element_outside_target_window` refusal then says the menu is
/// still open and recommends the foreground route that picks the item.
/// Admission is unchanged.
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
                 still on screen; click this item with delivery_mode \"foreground\" to pick it",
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
    use crate::ax::exact_target::GATE_PHASE_WINDOWSERVER;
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

    #[test]
    fn an_open_menu_that_names_no_window_recommends_the_foreground() {
        let unproven = facts(ElementAncestry::Unproven, false);
        let judged = |menu_open| {
            let asked = asked(BackgroundAction::AxSemantic);
            refused(asked.judge(&unproven, &Probe::default(), || menu_open))
        };
        let open = judged(true);
        assert_eq!(open.code, refusal_codes::ELEMENT_OUTSIDE_TARGET_WINDOW);
        assert_eq!(open.advice, Some("foreground"));
        assert!(open
            .reason
            .contains("take a fresh get_window_state snapshot"));
        assert!(open
            .reason
            .contains("a menu of this app is still on screen"));
        assert_eq!(judged(false).advice, Some("get_window_state"));
        let refusal = gate_refusal(42, 7, open.clone());
        assert!(
            matches!(refusal.fault(), Some(InputFault::Gate { refusal, .. }) if *refusal == open)
        );
    }

    #[test]
    fn an_open_menu_admits_nothing_more() {
        for element in [
            ElementAncestry::NotAddressed,
            ElementAncestry::ProvenDescendant,
            ElementAncestry::ProvenSemanticOnly,
            ElementAncestry::OutsideTargetWindow,
            ElementAncestry::Unproven,
        ] {
            for screen_locked in [false, true] {
                let facts = facts(element, screen_locked);
                for action in [
                    BackgroundAction::AxSemantic,
                    BackgroundAction::WindowPointer,
                    BackgroundAction::InsertText,
                    BackgroundAction::GenericKey,
                ] {
                    let asked = asked(action);
                    let plain = decide_background_input(asked.target(), &facts, action);
                    let closed = asked.judge(&facts, &Probe::default(), || false);
                    assert_eq!(closed, plain, "{element:?} {action:?}");
                    let open = asked.judge(&facts, &Probe::default(), || true);
                    assert_eq!(
                        open.is_execute(),
                        plain.is_execute(),
                        "{element:?} {action:?}"
                    );
                    if screen_locked {
                        assert_eq!(open, plain, "the lock keeps its refusal");
                    }
                }
            }
        }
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
            assert!(!refusal.reason.contains("  "), "{}", refusal.reason);
            (refusal.code, probe.label(&facts))
        };
        let app = refusal_codes::APP_UNRESPONSIVE;
        assert_eq!(judge(false, false, true), (app, Some("ax_timeout")));
        let locked = refusal_codes::SCREEN_LOCKED;
        assert_eq!(judge(true, false, true), (locked, None));
        let busy = WINDOWSERVER_BUSY;
        assert_eq!(judge(false, true, false), (busy, Some("hard_timeout_lock")));
        let refusal = gate_refusal(42, 7, lock_probe_timed_out());
        assert_eq!(refusal.code().as_deref(), Some(busy));
    }

    #[tokio::test]
    async fn a_stalled_gate_says_what_did_not_answer() {
        let pointer = asked(BackgroundAction::WindowPointer);
        for (phase, code, label) in [
            (
                GATE_PHASE_AX,
                refusal_codes::APP_UNRESPONSIVE,
                "hard_timeout_ax",
            ),
            (
                GATE_PHASE_SESSION_LOCK,
                WINDOWSERVER_BUSY,
                "hard_timeout_lock",
            ),
            (
                GATE_PHASE_WINDOWSERVER,
                WINDOWSERVER_BUSY,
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
            assert_eq!(pointer.stalled(stalled).code().as_deref(), Some(code));
        }
        let crashed: Result<(), _> = within(HARD_DEADLINE, |_| panic!("the worker failed")).await;
        assert_eq!(crashed, Err(Stalled::Worker));
    }
}

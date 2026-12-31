// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A request can retain one focus loan between native calls. A single
//! deadline worker owns restoration, including on cancellation and unwind.
//! No focus token comes from arguments, session labels or a preview frame.

use super::machine::{initialized, isolated, unpoisoned, DesktopSnapshot, State};
use super::{desktop, DesktopMode, DesktopState, Dispatch, Event, Window};
use crate::lanes::DesktopLease;
use anyhow::{bail, ensure, Result};
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

pub const MAX_BORROW_DURATION: Duration = Duration::from_secs(2);
pub const MAX_IDLE_GAP: Duration = Duration::from_millis(250);
// A background click can ask the WM for activation near the end of
// its 220 ms reaction interval. Allow another 100 ms for delivery. This
// costs no wait or lane ownership. Both limits start at worker completion.
const PASSIVE_GUARD: Duration = Duration::from_millis(320);
const MAPPING_GUARD: Duration = Duration::from_millis(900);
// After a confirmed handback a delayed transient can take focus again.
// This observation owns no input lane. Its budget starts at the prior event.
const HANDOFF_GRACE: Duration = Duration::from_millis(100);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
const VALIDATE_LIMIT: Duration = Duration::from_millis(50);

/// What a protected action did with the user's focus. Direct foreground
/// actions never need a loan.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Active,
    Borrowed,
    Background,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Acquiring,
    Holding,
    // After a quiet background result or confirmed handback, the lane
    // is free while we watch for a delayed activation by this target.
    Watching(Instant),
    Draining,
    Restoring,
}

/// Why a loan ends when another window takes the focus.
const FOCUS_MOVED: &str = "focus moved away from the guarded window";

/// One request, whose loan this is.
#[derive(Default)]
pub(super) struct Owner {
    /// Whether the request uses the isolated desktop. A direct one never
    /// does: its end seals this with `false`, so a late blocking task cannot
    /// acquire a loan.
    attached: OnceLock<bool>,
    stopped: OnceLock<&'static str>,
    failure: OnceLock<FocusCleanupError>,
}

impl Owner {
    /// Refuse further input once the request was stopped.
    fn go(&self) -> Result<()> {
        match self.stopped.get() {
            Some(why) => bail!("input interrupted: {why}"),
            None => Ok(()),
        }
    }

    fn stop(&self, why: &'static str) {
        self.stopped.get_or_init(|| why);
    }

    fn is_attached(&self) -> bool {
        self.attached.get() == Some(&true)
    }

    /// Read or change this request's loan, if it holds one.
    fn with_loan<T>(self: &Arc<Self>, f: impl FnOnce(&mut Loan) -> T) -> Option<T> {
        if !self.is_attached() {
            return None;
        }
        desktop().lock().loan_of(self).map(f)
    }

    fn check(self: &Arc<Self>, mode: DesktopMode) -> Result<()> {
        if mode == DesktopMode::Background {
            self.with_loan(|loan| loan.check_worker(Instant::now()));
        }
        self.go()
    }

    /// Take the loan back, unless it only watches for a late reaction.
    fn release(self: &Arc<Self>) {
        let live = |loan: &mut Loan| loan.live().then(|| loan.revoke("request interrupted"));
        if self.with_loan(live).flatten().is_some() {
            desktop().notify();
        }
    }
}

/// Only a returned restore error proves that the native worker and any
/// outstanding releases drained and the restore callback finished normally.
#[derive(Clone, Debug, thiserror::Error)]
pub enum FocusCleanupError {
    #[error("input may have been sent, but restoring focus failed: {0}")]
    Restore(String),
    #[error("input may have been sent; native focus cleanup still pending")]
    Pending,
    #[error("input may have been sent, but restoring focus failed: restore panicked")]
    Panicked,
}

/// A late reaction can restore only its original target, never a third
/// application. The OS hook rechecks that fact just before changing focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Release {
    Request,
    Interrupted,
    LateReaction,
    LateModal(Window),
}

/// A second, one-shot readback for an owned dialog after handback. Only
/// an adapter that can check modality, parentage and user activity opts in.
pub type OnDialog = Box<dyn FnOnce(Window) -> Result<()> + Send>;
type Restore = Box<dyn FnOnce(Release) -> Result<Option<OnDialog>> + Send>;

pub(super) struct Loan {
    owner: Arc<Owner>,
    // Keep the original desktop lane pinned through the last native release
    // and the restore readback, even if the requesting future is gone.
    call: Option<DesktopLease>,
    target: Window,
    prior: Window,
    mode: Mode,
    phase: Phase,
    busy: bool,
    releases: usize,
    started: Instant,
    last_input: Instant,
    ended: Instant,
    ticket: u64,
    drag: Option<HeldDrag>,
    restore: Option<Restore>,
    release: Release,
}

/// Our own button is down for a drag in the target; see [`Dispatch::drag`].
#[derive(Clone, Copy)]
struct HeldDrag {
    since: Instant,
    /// The hard limit while the button is down.
    until: Instant,
}

impl State {
    fn loan_of(&mut self, owner: &Arc<Owner>) -> Option<&mut Loan> {
        self.loan.as_mut().filter(|l| l.is_of(owner))
    }
}

impl Loan {
    /// The window this loan guards.
    pub(super) fn target(&self) -> Window {
        self.target
    }

    /// A held loan on `target`, for tests outside this module.
    #[cfg(test)]
    pub(super) fn holding_for_test(target: Window) -> Self {
        let now = Instant::now();
        Self {
            owner: Arc::default(),
            call: None,
            target,
            prior: Window::default(),
            mode: Mode::Borrowed,
            phase: Phase::Holding,
            busy: false,
            releases: 0,
            started: now,
            last_input: now,
            ended: now,
            ticket: 0,
            drag: None,
            restore: None,
            release: Release::Request,
        }
    }

    fn is_of(&self, owner: &Arc<Owner>) -> bool {
        Arc::ptr_eq(owner, &self.owner)
    }

    /// Not merely watching for a late reaction.
    fn live(&self) -> bool {
        !matches!(self.phase, Phase::Watching(_))
    }

    /// No native call of the worker, nor a release it still owes, is running.
    fn idle(&self) -> bool {
        !self.busy && self.releases == 0
    }

    fn deadline(&self) -> Option<Instant> {
        if let Phase::Watching(end) = self.phase {
            return Some(end);
        }
        (self.mode == Mode::Borrowed).then(|| {
            if let Some(drag) = self.drag {
                return drag.until;
            }
            let wall = self.started + MAX_BORROW_DURATION;
            if self.phase == Phase::Acquiring || self.busy {
                wall
            } else {
                wall.min(self.last_input.max(self.ended) + MAX_IDLE_GAP)
            }
        })
    }

    /// Answers whether the drag is under way: a loan that has ended stays so.
    fn begin_drag(&mut self, now: Instant, length: Duration) -> bool {
        self.expire(now);
        let holds = self.phase == Phase::Holding && self.release == Release::Request;
        self.drag = holds.then(|| HeldDrag {
            since: now,
            until: now + length + MAX_BORROW_DURATION,
        });
        holds
    }

    /// The time the button was down does not count as borrowed, so a long drag
    /// leaves the rest of the action the budget it had before the press.
    fn end_drag(&mut self, now: Instant) {
        if let Some(drag) = self.drag.take() {
            self.started += now.saturating_duration_since(drag.since);
        }
    }

    fn revoke(&mut self, why: &'static str) {
        if self.release == Release::Request {
            self.release = Release::Interrupted;
        }
        self.owner.stop(why);
        self.yield_focus();
    }

    fn yield_focus(&mut self) {
        if self.phase != Phase::Restoring {
            self.phase = Phase::Draining;
        }
    }

    fn expire(&mut self, now: Instant) {
        if self.mode == Mode::Borrowed
            && self.release == Release::Request
            && self.deadline().is_some_and(|limit| now >= limit)
        {
            self.revoke("borrowed focus expired");
        }
    }

    /// A closed target stops the request only through a worker still using it.
    fn check_worker(&mut self, now: Instant) {
        self.expire(now);
        if self.busy && self.release == Release::Interrupted {
            self.revoke("target closed");
        }
    }

    fn watch(&mut self, end: Instant) {
        self.phase = Phase::Watching(end);
        self.call = None;
        self.release = Release::LateReaction;
    }

    // Fold in notifications from the native readback through the end of
    // its callback. Missing prior evidence or a journal gap disarms the
    // guard. A selection in that gap must never be followed by a restore.
    fn watch_handback(&mut self, state: &State, before: u64, check: OnDialog) -> bool {
        if self.mode != Mode::Borrowed
            || (self.owner.stopped.get().is_none() && self.release != Release::Interrupted)
            || self.prior.pid == 0
            || self.prior.pid == self.target.pid
            || state.view.epoch - before > state.changes.len() as u64
        {
            return false;
        }
        let mut events = state.changes.iter().skip_while(|change| change.0 <= before);
        let Some(&(_, at, _)) = events.find(|(_, _, e)| *e == Event::Focus(self.prior)) else {
            return false;
        };
        self.watch(at + HANDOFF_GRACE);
        self.restore = Some(Box::new(move |release| {
            if let Release::LateModal(dialog) = release {
                check(dialog)?;
            }
            Ok(None)
        }));
        for &(epoch, _, event) in events {
            self.observe(event, epoch);
        }
        true
    }

    pub(super) fn observe(&mut self, event: Event, epoch: u64) {
        match (self.release, self.phase) {
            (Release::LateModal(dialog), _) => self.observe_dialog(dialog, event),
            (_, Phase::Draining | Phase::Restoring) => {}
            (_, Phase::Watching(end)) => self.observe_late(end, event),
            (_, Phase::Acquiring | Phase::Holding) => self.observe_held(event, epoch),
        }
    }

    // The first dialog can still be waiting for native readback.
    // Preserve a switch even if it is over by the next snapshot.
    fn observe_dialog(&mut self, dialog: Window, event: Event) {
        let retire = match event {
            Event::Focus(w) => w != Window::default() && w != dialog,
            Event::Close(w) => [self.prior, self.target, dialog]
                .iter()
                .any(|id| id.matches_notice(w)),
            Event::Disconnected | Event::Menu(_, true) => true,
            _ => false,
        };
        if retire {
            self.release = Release::Interrupted;
        }
    }

    fn observe_late(&mut self, end: Instant, event: Event) {
        let now = Instant::now();
        if now >= end {
            return;
        }
        let own = |w: Window| w.pid != 0 && w.pid == self.target.pid;
        let dialog = self.mode == Mode::Borrowed;
        match event {
            Event::Open(w) | Event::Modal(w) if own(w) && self.mode == Mode::Background => {
                self.phase = Phase::Watching(self.last_input + MAPPING_GUARD);
            }
            Event::Focus(w) if w != self.prior && w != Window::default() => {
                let answer = own(w)
                    && self.prior.pid != w.pid
                    && (!dialog || (w.id != 0 && w.id != self.target.id));
                // If a successor holds the lane, its action wins.
                self.phase = match answer.then(DesktopLease::try_claim).flatten() {
                    Some(lease) => {
                        if dialog {
                            self.release = Release::LateModal(w);
                        }
                        self.call = Some(lease);
                        Phase::Draining
                    }
                    None => Phase::Watching(now),
                };
            }
            Event::Disconnected => self.phase = Phase::Watching(now),
            _ => {}
        }
    }

    fn observe_held(&mut self, event: Event, epoch: u64) {
        let (target, prior) = (self.target, self.prior);
        // A missing PID cannot hide a menu or modal on the guarded
        // native id. This test can only veto input, never grant it.
        let affects_target =
            |w: Window| (w.pid != 0 && w.pid == target.pid) || (w.id != 0 && w.id == target.id);
        match event {
            Event::Disconnected => return self.revoke("desktop event stream disconnected"),
            Event::Modal(w) if affects_target(w) => {
                return self.revoke("target opened a modal window")
            }
            Event::Menu(w, true) if affects_target(w) => {
                return self.revoke("target opened a menu")
            }
            Event::Close(w) if w.id != 0 && target.matches_notice(w) => {
                self.release = Release::Interrupted;
                if self.phase == Phase::Acquiring {
                    return self.revoke("target closed");
                }
                return self.yield_focus();
            }
            // A cleared selection, an unassigned modal/menu or a changed
            // surface needs another native proof before input. A later
            // focus notification cannot repair this ticket.
            Event::Focus(w) if w == Window::default() => return,
            Event::Modal(w) | Event::Menu(w, true) if w.pid == 0 => return,
            Event::Configure(w) if w.id == target.id => return,
            // A program can show a window of its own for what a drag carries
            // (File Explorer does). While our button is down that is the drag
            // itself. A dialog or menu, or a window that takes the focus,
            // still ends the loan through its own notice.
            Event::Open(w) if self.drag.is_some() && w.id != 0 && w.id != target.id => {}
            Event::Open(w) if affects_target(w) => return,
            Event::Close(w) if affects_target(w) && (w.id == 0 || w.id == target.id) => return,
            Event::Focus(w) => {
                let matches = |want: Window| {
                    (w.id == 0 || w.id == want.id)
                        && (w.pid == 0 || want.pid == 0 || w.pid == want.pid)
                };
                let (mode, phase) = (self.mode, self.phase);
                let expected = if mode == Mode::Background {
                    prior
                } else {
                    target
                };
                if !matches(expected) && !(phase == Phase::Acquiring && matches(prior)) {
                    tracing::warn!(
                        ?w,
                        ?expected,
                        ?prior,
                        ?mode,
                        ?phase,
                        "revoking focus loan: focus moved away from guarded window"
                    );
                    return self.revoke(FOCUS_MOVED);
                }
            }
            _ => {}
        }
        if self.ticket + 1 == epoch {
            self.ticket = epoch;
        }
    }
}

impl Dispatch {
    pub(crate) async fn prepare(
        &self,
        target: Window,
        foreground: bool,
    ) -> Result<Option<DesktopLease>> {
        let Some(owner) = &self.owner else {
            return Ok(None);
        };
        owner.go()?;
        let Some(desktop) = isolated().filter(|_| owner.is_attached()) else {
            return Ok(None);
        };
        let limit = tokio::time::Instant::now() + DRAIN_TIMEOUT;
        loop {
            let changed = desktop.wake.notified();
            {
                let mut state = desktop.lock();
                owner.go()?;
                let Some(loan) = state.loan_of(owner) else {
                    return Ok(None);
                };
                loan.expire(Instant::now());
                if self.mode == DesktopMode::Background
                    && loan.phase == Phase::Holding
                    && loan.target == target
                    && foreground == (loan.mode != Mode::Background)
                {
                    ensure!(loan.idle(), "a native worker is still running");
                    return Ok(loan.call.clone());
                }
                // A target or mode handoff must release the preceding one first.
                loan.yield_focus();
                desktop.changed.notify_all();
            }
            tokio::time::timeout_at(limit, changed)
                .await
                .map_err(|_| anyhow::anyhow!("prior desktop action is still draining"))?;
        }
    }

    pub fn interrupt(&self, why: &'static str) {
        if let Some(owner) = &self.owner {
            owner.stop(why);
            owner.attached.get_or_init(|| false);
            owner.release();
        }
    }

    /// A preflight refusal can be resolved by the caller before a guard
    /// exists (e.g. by resolving a stale element). Once a worker has taken
    /// responsibility for focus, errors are terminal for its owner.
    pub(crate) fn action_failed(&self) {
        if let Some(owner) = &self.owner {
            owner.release();
        }
    }

    /// Transfer a required key/button release into a recovery worker.
    /// Cancellation can revoke input but cannot abandon this obligation.
    pub fn pending_release(&self) -> Option<PendingRelease> {
        let owe = |loan: &mut Loan| {
            loan.releases += usize::from(loan.busy);
            loan.busy.then_some(PendingRelease(()))
        };
        self.owner.as_ref()?.with_loan(owe)?
    }

    /// This request's loan on the isolated desktop. The foreground route has
    /// none.
    fn on_loan<T>(&self, f: impl FnOnce(&mut Loan) -> T) -> Option<T> {
        let owner = self.owner.as_ref()?;
        (self.mode == DesktopMode::Background).then(|| owner.with_loan(f))?
    }

    /// A native adapter can share its original save/restore transaction
    /// across calls. This observation never substitutes for validation.
    pub fn focus_guard(&self) -> Option<(Mode, Window)> {
        self.on_loan(|loan| (loan.mode, loan.target))
    }

    pub(crate) fn yield_foreground_unless(&self, next: Option<Window>) {
        self.on_loan(|loan| {
            if loan.mode != Mode::Background && Some(loan.target) != next {
                loan.yield_focus();
                desktop().notify();
            }
        });
    }

    /// A drag of `length` is about to press the button. Until the returned
    /// guard drops, the loan lasts as long as the drag does, and a window that
    /// the target opens for what it carries does not end it. Every other
    /// interruption still does. Take it before the press is admitted, and drop
    /// it once the button is up.
    pub fn drag(&self, length: Duration) -> DragHold {
        let begun = self.on_loan(|loan| loan.begin_drag(Instant::now(), length));
        DragHold(self.owner.clone().filter(|_| begun == Some(true)))
    }

    /// Check cancellation without extending the native input idle deadline.
    /// An activation can race the deadline worker while still Acquiring.
    pub fn check(&self) -> Result<()> {
        self.owner
            .as_ref()
            .map_or(Ok(()), |owner| owner.check(self.mode))
    }

    /// A latched interruption, read without taking the desktop lock.
    pub fn stopped(&self) -> Option<&'static str> {
        self.owner.as_ref()?.stopped.get().copied()
    }

    /// Optional reads and activation attempts share the hard input budget.
    /// Native releases and restore readback have independent cleanup bounds.
    pub fn limit(&self, deadline: Instant) -> Instant {
        if self.stopped().is_some() {
            return Instant::now().min(deadline);
        }
        let end = self
            .on_loan(|loan| {
                if loan.busy && loan.release == Release::Interrupted {
                    Some(Instant::now())
                } else {
                    loan.deadline()
                }
            })
            .flatten();
        end.map_or(deadline, |end| end.min(deadline))
    }

    /// Admission of a native send, immediately before handing it to the OS.
    /// A release of a key or button already down must bypass this veto.
    pub fn admit(&self) -> Result<()> {
        self.permit(true)
    }

    fn permit(&self, sending: bool) -> Result<()> {
        let Some(owner) = &self.owner else {
            return Ok(());
        };
        if self.mode == DesktopMode::Background && owner.is_attached() {
            let state = &mut *desktop().lock();
            if let Some(loan) = state.loan.as_mut().filter(|l| l.is_of(owner)) {
                let now = Instant::now();
                loan.check_worker(now);
                let (ticket, epoch) = (loan.ticket, state.view.epoch);
                if loan.phase != Phase::Holding || !loan.busy {
                    loan.revoke("no checked worker owns the desktop");
                } else if ticket != epoch {
                    let recent: Vec<_> = state.changes.iter().filter(|c| c.0 > ticket).collect();
                    tracing::warn!(
                        ticket,
                        epoch,
                        target = ?loan.target,
                        prior = ?loan.prior,
                        mode = ?loan.mode,
                        ?recent,
                        "revoking focus loan: desktop changed after target validation"
                    );
                    loan.revoke("desktop changed after target validation");
                }
                if sending && owner.stopped.get().is_none() {
                    loan.last_input = now;
                }
                desktop().changed.notify_all();
            }
        }
        owner.go()
    }

    /// Admit press `index` of one double or triple click on `target`. `live`
    /// reads whether the target can still take the press and which window is
    /// in front.
    ///
    /// The first press can make the target activate itself (a web view hosted
    /// in a native window does). The loan ends then, as it must for a new
    /// action, but the rest of the same burst still lands on the window it was
    /// aimed at. Any other interruption (request cancellation, a closed
    /// target, an opened modal or menu, a switch to a third window) aborts it.
    pub fn admit_press(
        &self,
        index: usize,
        target: u64,
        prior: u64,
        live: impl FnOnce() -> (bool, u64),
    ) -> Result<()> {
        let Err(error) = self.admit() else {
            return Ok(());
        };
        if index == 0 {
            return Err(error);
        }
        let (alive, front) = live();
        let seen = desktop().snapshot();
        if self_activated(self.stopped(), alive, front, &seen, target, prior) {
            return Ok(());
        }
        tracing::warn!(index, alive, front, ?seen, target, prior, %error, "aborting the rest of a click burst");
        Err(error)
    }
}

/// Whether the loan ended only because the target itself announced focus,
/// whether or not it also took the live front from `prior`.
fn self_activated(
    stopped: Option<&str>,
    alive: bool,
    front: u64,
    seen: &DesktopSnapshot,
    target: u64,
    prior: u64,
) -> bool {
    let allowed = |id: u64| id != 0 && (id == target || id == prior);
    stopped == Some(FOCUS_MOVED)
        && alive
        && allowed(front)
        && seen.menu.is_none()
        && seen.focus.is_some_and(|w| allowed(w.id))
}

/// A drag's button is down; see [`Dispatch::drag`].
#[must_use]
pub struct DragHold(Option<Arc<Owner>>);
impl Drop for DragHold {
    fn drop(&mut self) {
        if let Some(owner) = &self.0 {
            owner.with_loan(|loan| loan.end_drag(Instant::now()));
            // The deadline can be nearer again than the one the timer awaits.
            desktop().changed.notify_all();
        }
    }
}

#[must_use]
pub struct PendingRelease(());
impl Drop for PendingRelease {
    fn drop(&mut self) {
        let mut state = desktop().lock();
        let loan = state.loan.as_mut().expect("release retains loan");
        loan.releases -= 1;
        desktop().changed.notify_all();
    }
}

struct Cancel(Dispatch);
impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.interrupt("request ended");
    }
}

/// Bind direct actions, run_steps and a live plan to the same
/// request. Nested tools and SDK operations never open a second owner.
pub async fn request<F: Future>(future: F) -> Result<F::Output> {
    let mut context = Dispatch::current();
    if context.owner.is_some() {
        return Ok(future.await);
    }
    let owner = Arc::new(Owner::default());
    context.owner = Some(owner.clone());
    let _cancel = Cancel(context.clone());
    let result = context.scope(future).await;
    if *owner.attached.get_or_init(|| false) {
        desktop().finish(&owner);
        desktop().drain(&owner).await?;
    }
    Ok(result)
}

/// Covers the actual worker, including any native drain or compensation.
/// Only an exact target proof can move Acquiring to Holding.
pub struct Worker {
    owner: Arc<Owner>,
    mode: DesktopMode,
    single: bool,
    pub first: bool,
}

impl Worker {
    pub fn begin(
        target: Window,
        prior: Window,
        mode: Mode,
        restore: impl FnOnce(Release) -> Result<()> + Send + 'static,
    ) -> Result<Self> {
        let restore = |reason| restore(reason).map(|()| None);
        Self::begin_with_modal_guard(target, prior, mode, restore)
    }

    /// Return a follow-up check only after a positive native handback.
    /// No active loan or new input can be created by that check.
    pub fn begin_with_modal_guard(
        target: Window,
        prior: Window,
        mode: Mode,
        restore: impl FnOnce(Release) -> Result<Option<OnDialog>> + Send + 'static,
    ) -> Result<Self> {
        let context = Dispatch::current();
        if context.mode == DesktopMode::Foreground {
            return Self::direct();
        }
        let single = context.owner.is_none();
        let owner = context.owner.unwrap_or_default();
        let attached = *owner.attached.get_or_init(|| true);
        ensure!(attached, "input interrupted: request ended");
        let desktop = desktop();
        let mut state = desktop.lock();
        desktop.ensure_timer(&mut state)?;
        owner.go()?;
        let first = state.loan.is_none();
        let ticket = state.view.epoch;
        let now = Instant::now();
        if let Some(loan) = &mut state.loan {
            loan.expire(now);
            ensure!(
                loan.is_of(&owner)
                    && loan.idle()
                    && loan.phase == Phase::Holding
                    && loan.target == target
                    && (mode == Mode::Background) == (loan.mode == Mode::Background),
                "prior desktop action has not released focus"
            );
            if mode == Mode::Background && loan.prior != prior {
                loan.revoke("the original background focus changed");
                desktop.notify();
                bail!("input interrupted: the original background focus changed");
            }
            loan.busy = true;
        } else {
            desktop.enter();
            state.loan = Some(Loan {
                owner: owner.clone(),
                call: context.call,
                target,
                prior,
                mode,
                phase: Phase::Acquiring,
                busy: true,
                releases: 0,
                started: now,
                last_input: now,
                ended: now,
                ticket,
                drag: None,
                restore: Some(Box::new(restore)),
                release: Release::Request,
            });
            desktop.changed.notify_all();
        }
        Ok(Self {
            owner,
            mode: DesktopMode::Background,
            single,
            first,
        })
    }

    /// Keep the normal cancellation and input-lane obligations, with no
    /// timer, activation watcher, prior window or restoration callback.
    pub fn direct() -> Result<Self> {
        let context = Dispatch::current();
        ensure!(
            context.mode == DesktopMode::Foreground,
            "foreground desktop required"
        );
        context.check()?;
        Ok(Self {
            owner: context.owner.unwrap_or_default(),
            mode: context.mode,
            single: false,
            first: true,
        })
    }

    /// Check the actual loan, including standalone workers, without admitting
    /// input or moving the validation ticket. Use this after a native wait
    /// before starting another operation with the remaining budget.
    pub fn check(&self) -> Result<()> {
        self.owner.check(self.mode)
    }

    /// Native helpers used outside the registry (e.g. an OS setup wizard)
    /// have the same send veto and cleanup obligations as a normal request.
    pub fn run<T>(&self, body: impl FnOnce() -> Result<T>) -> Result<T> {
        let context = Dispatch {
            owner: Some(self.owner.clone()),
            mode: self.mode,
            ..Dispatch::current()
        };
        context.run(|| {
            // Starting work, resolving an element and reading state do
            // not count as input for the idle deadline.
            context.permit(false)?;
            let result = body();
            if result.is_err() {
                context.interrupt("native action failed");
            }
            result
        })
    }

    /// A native queue can have unread input even after the Rust worker
    /// returns. In that case reactivating the prior app would redirect it.
    pub fn leave_focus(&self, reason: &'static str) {
        if self.mode == DesktopMode::Foreground {
            return self.owner.stop(reason);
        }
        let mut state = desktop().lock();
        let loan = state.loan.as_mut().expect("worker retains loan");
        loan.restore = None;
        loan.revoke(reason);
    }

    /// Validate without holding the desktop mutex over native calls. A
    /// concurrent notification can invalidate the read. Retry only then,
    /// with an absolute cap even under a continuous stream of changes.
    pub fn validate(&self, mut read: impl FnMut() -> Result<()>) -> Result<()> {
        if self.mode == DesktopMode::Foreground {
            return read();
        }
        let end = Instant::now() + VALIDATE_LIMIT;
        loop {
            let epoch = desktop().snapshot().epoch;
            read()?;
            match self.checked(epoch) {
                Err(_) if self.owner.stopped.get().is_none() && Instant::now() < end => {}
                result => return result,
            }
        }
    }

    /// Catch a loss between the native read and sending, even if focus came
    /// back in the meantime. A fresh read can replace a stale geometry proof.
    fn checked(&self, epoch: u64) -> Result<()> {
        let mut state = desktop().lock();
        let current = state.view.epoch;
        let loan = state.loan.as_mut().expect("the worker owns a loan");
        let now = Instant::now();
        loan.check_worker(now);
        self.owner.go()?;
        ensure!(epoch == current, "desktop changed during native validation");
        if loan.phase == Phase::Acquiring {
            loan.last_input = now;
            desktop().changed.notify_all();
        }
        loan.phase = Phase::Holding;
        loan.ticket = epoch;
        Ok(())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if self.mode == DesktopMode::Foreground {
            return;
        }
        let desktop = desktop();
        let mut state = desktop.lock();
        let loan = state.loan.as_mut().expect("drain before release");
        loan.busy = false;
        loan.ended = Instant::now();
        if loan.mode == Mode::Background {
            loan.last_input = loan.ended;
        }
        if loan.phase == Phase::Acquiring || std::thread::panicking() {
            loan.revoke("native action failed");
        } else if self.single {
            loan.yield_focus();
        }
        desktop.notify();
        // Non-registry callers have no outer request to join cleanup.
        if self.single {
            let restored = |s: &mut State| s.loan_of(&self.owner).is_some();
            let cleanup = desktop
                .changed
                .wait_timeout_while(state, DRAIN_TIMEOUT, restored);
            drop(unpoisoned(cleanup));
        }
    }
}

/// A successor that just acquired the lane cancels any queued background
/// observation (even before isolation begins) and wins over a passive handback,
/// whether it will borrow focus again or leave the target in front.
pub(crate) fn acquired() {
    acquired_on(initialized());
}

pub(super) fn acquired_on(desktop: Option<&DesktopState>) {
    if let Some(desktop) = desktop {
        desktop.cancel_pending_observe();
        if desktop.is_isolated() {
            desktop.supersede();
        }
    }
}

impl DesktopState {
    fn supersede(&self) {
        let mut state = self.lock();
        if state.loan.as_ref().is_some_and(|loan| !loan.live()) {
            state.loan = None;
            self.notify();
        }
    }

    /// Join only the revoked worker that was still draining when the
    /// caller disconnected. A subsequent request cannot extend this wait.
    pub async fn drain_cancelled(&self) -> Result<()> {
        let stopped = |l: &&Loan| l.live() && l.owner.stopped.get().is_some();
        let owner = |l: &Loan| l.owner.clone();
        let current = self.lock().loan.as_ref().filter(stopped).map(owner);
        match current {
            Some(owner) => self.drain(&owner).await,
            None => Ok(()),
        }
    }

    async fn drain(&self, owner: &Arc<Owner>) -> Result<()> {
        let end = tokio::time::Instant::now() + DRAIN_TIMEOUT;
        loop {
            let changed = self.wake.notified();
            if !self.lock().loan_of(owner).is_some_and(|loan| loan.live()) {
                break;
            }
            // A wedged native call retains the lane. Never admit a
            // successor or claim a successful restore on timeout.
            tokio::time::timeout_at(end, changed)
                .await
                .map_err(|_| FocusCleanupError::Pending)?;
        }
        match owner.failure.get() {
            Some(error) => Err(error.clone().into()),
            None => Ok(()),
        }
    }

    /// Status of a single post-handback correction. An empty selection
    /// requires another notification. A switch retires the claim for good.
    pub fn late_dialog_selected(&self, dialog: Window) -> Option<bool> {
        let state = self.lock();
        if state.loan.as_ref().map(|l| l.release) != Some(Release::LateModal(dialog)) {
            return Some(false);
        }
        state.view.focus.map(|focused| focused == dialog)
    }

    /// Compare a platform's idle clock against our own input when deciding
    /// whether a foreground selection belongs to the user during cleanup.
    /// Includes active guards, whose cleanup can also race an app switch.
    pub fn last_foreground_input(&self) -> Option<Instant> {
        let state = self.lock();
        let loan = state.loan.as_ref()?;
        (loan.mode != Mode::Background).then_some(loan.last_input)
    }

    /// Final native popup checks share the loan's input clock. A toolkit
    /// guard cannot start another interval after a slow worker or extend
    /// either hard deadline. Only the current worker or its restore callback
    /// can use this while it holds the desktop lane.
    pub fn guard_until(&self, interval: Duration) -> Instant {
        match &self.lock().loan {
            Some(loan) if loan.mode == Mode::Borrowed => (loan.last_input
                + interval.min(MAX_IDLE_GAP))
            .min(loan.started + MAX_BORROW_DURATION),
            _ => Instant::now(),
        }
    }

    fn finish(&self, owner: &Arc<Owner>) {
        let mut state = self.lock();
        owner.stop("request ended");
        let Some(loan) = state.loan_of(owner).filter(|loan| loan.live()) else {
            return;
        };
        if loan.mode == Mode::Background && loan.idle() && loan.phase == Phase::Holding {
            loan.watch(loan.last_input + PASSIVE_GUARD);
        } else {
            loan.yield_focus();
        }
        self.notify();
    }

    fn ensure_timer(&'static self, state: &mut State) -> Result<()> {
        if !state.timer {
            let timer = std::thread::Builder::new().name("cua-focus".into());
            timer.spawn(move || self.timer())?;
            state.timer = true;
        }
        Ok(())
    }

    fn timer(&self) {
        let mut state = self.lock();
        loop {
            let now = Instant::now();
            let due = match &mut state.loan {
                None => None,
                Some(loan) => {
                    loan.expire(now);
                    match loan.phase {
                        Phase::Watching(end) if now >= end => {
                            state.loan = None;
                            self.notify();
                            continue;
                        }
                        Phase::Draining if loan.idle() => {
                            state = self.restore(state);
                            self.notify();
                            continue;
                        }
                        Phase::Draining => None,
                        _ => loan.deadline(),
                    }
                }
            };
            state = match due {
                Some(end) => {
                    let left = end.saturating_duration_since(now);
                    unpoisoned(self.changed.wait_timeout(state, left)).0
                }
                None => unpoisoned(self.changed.wait(state)),
            };
        }
    }

    /// Give focus back outside the lock: a native callback can itself wait on
    /// desktop events.
    fn restore<'a>(&'a self, mut state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        let before = state.view.epoch;
        let loan = state.loan.as_mut().expect("a loan drains");
        loan.phase = Phase::Restoring;
        let (restore, release) = (loan.restore.take(), loan.release);
        drop(state);
        let restored = catch_unwind(AssertUnwindSafe(|| {
            restore.map_or(Ok(None), |restore| restore(release))
        }));
        let mut state = self.lock();
        let mut loan = state.loan.take().expect("a restoring loan stays");
        let error = match restored {
            Ok(Ok(Some(check))) => {
                if loan.watch_handback(&state, before, check) {
                    state.loan = Some(loan);
                }
                return state;
            }
            Ok(Ok(None)) => return state,
            Ok(Err(error)) => FocusCleanupError::Restore(error.to_string()),
            Err(_) => FocusCleanupError::Panicked,
        };
        let _ = loan.owner.failure.set(error);
        loan.owner.stop("prior focus could not be restored");
        state
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop_state::spawn_blocking;
    use std::sync::atomic::{AtomicBool, Ordering};

    const TARGET: Window = Window { id: 4, pid: 10 };
    const PRIOR: Window = Window { id: 5, pid: 11 };

    #[tokio::test]
    async fn direct_input_skips_focus_work_but_still_honors_stop() {
        let dispatch = DesktopMode::Foreground
            .scope(request(async {
                let dispatch = Dispatch::current();
                assert_eq!(dispatch.mode, DesktopMode::Foreground);
                dispatch.start_view(TARGET);
                let worker = Worker::begin(TARGET, PRIOR, Mode::Borrowed, |_| {
                    panic!("direct input must not restore")
                })
                .unwrap();
                let mut reads = 0;
                worker
                    .validate(|| {
                        reads += 1;
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(reads, 1);
                worker
                    .run(|| {
                        assert!(Dispatch::current().focus_guard().is_none());
                        assert!(Dispatch::current().pending_release().is_none());
                        Dispatch::current().admit()
                    })
                    .unwrap();
                assert!(dispatch.owner.as_ref().unwrap().attached.get().is_none());
                assert!(
                    DesktopMode::prior::<Window>(|| panic!("unexpected foreground probe"))
                        .is_none()
                );
                assert!(!super::super::UndoWatch::arm().is_armed());
                dispatch.interrupt("stop");
                assert!(worker.run::<()>(|| panic!("late send")).is_err());
                dispatch
            }))
            .await
            .unwrap();
        assert!(dispatch.admit().is_err());
        // Even a detached child explicitly opting back into background
        // delivery cannot create a new loan after its request has finished.
        dispatch
            .for_session_tool(
                "click",
                Some(crate::action_record::RequestedDelivery::Background),
                "test",
            )
            .run(|| {
                assert!(
                    Worker::begin(TARGET, PRIOR, Mode::Background, |_| panic!("no loan")).is_err()
                );
            });
    }

    #[tokio::test]
    async fn host_and_tool_mode_propagate_to_native_workers_without_leaking() {
        let delivery = Some(crate::action_record::RequestedDelivery::Foreground);
        assert_eq!(
            Dispatch::current()
                .for_session_tool("click", delivery, "test")
                .mode,
            DesktopMode::Background
        );
        DesktopMode::Foreground
            .scope(async {
                let direct = Dispatch::current().for_session_tool("click", delivery, "test");
                assert_eq!(direct.mode, DesktopMode::Foreground);
                assert!(spawn_blocking(DesktopMode::foreground).await.unwrap());
                let isolated = direct.for_session_tool(
                    "click",
                    Some(crate::action_record::RequestedDelivery::Background),
                    "test",
                );
                assert_eq!(isolated.mode, DesktopMode::Background);
                isolated
                    .scope(async {
                        assert_eq!(
                            spawn_blocking(DesktopMode::current).await.unwrap(),
                            DesktopMode::Background
                        );
                        assert_eq!(DesktopMode::prior(|| Some(PRIOR)), Some(PRIOR));
                    })
                    .await;
                assert!(DesktopMode::foreground());
            })
            .await;
        assert_eq!(DesktopMode::current(), DesktopMode::Background);
    }

    fn borrowed(hub: &DesktopState) -> bool {
        let state = hub.lock();
        let live = |l: &Loan| l.mode == Mode::Borrowed && l.live();
        state.loan.as_ref().is_some_and(live)
    }

    #[test]
    fn foreground_cursor_is_scoped_to_a_live_opt_in() {
        use crate::agent_cursor::{forget_input_origin, overlay_suppressed, set_explicit_cursor};
        let key = "test.explicit.foreground.cursor";
        let args = serde_json::json!({"session":key});
        let visible = || {
            Dispatch {
                mode: DesktopMode::Foreground,
                ..Default::default()
            }
            .for_session_tool("click", None, key)
            .run(|| {
                use cua_driver_contract::Platform::{Linux, Macos, Windows};
                let visible = !overlay_suppressed(key);
                for platform in [Linux, Macos, Windows] {
                    let id = crate::command::Call::parse(&args).cursor_key(platform);
                    assert_eq!(id, if visible { key } else { "" });
                }
                visible
            })
        };
        assert!(!visible());
        set_explicit_cursor(key, true);
        assert!(visible());
        set_explicit_cursor(key, false);
        assert!(!visible());
        set_explicit_cursor(key, true);
        forget_input_origin(key);
        assert!(!visible());
    }

    fn loan(start: Instant) -> Loan {
        Loan {
            owner: Arc::default(),
            target: TARGET,
            prior: PRIOR,
            mode: Mode::Borrowed,
            call: None,
            phase: Phase::Holding,
            busy: false,
            releases: 0,
            started: start,
            last_input: start,
            ended: start,
            ticket: 0,
            drag: None,
            restore: None,
            release: Release::Request,
        }
    }

    #[test]
    fn wall_and_idle_are_independent_inclusive_limits() {
        let start = Instant::now();
        let mut held = loan(start);
        held.observe(Event::Focus(TARGET), 1);
        held.expire(start + MAX_IDLE_GAP - Duration::from_nanos(1));
        assert_eq!(held.phase, Phase::Holding);
        held.expire(start + MAX_IDLE_GAP);
        assert_eq!(held.phase, Phase::Draining);
        let mut held = loan(start);
        for i in 1..20 {
            let now = start + Duration::from_millis(i * 100);
            held.expire(now);
            assert_eq!(held.phase, Phase::Holding);
            held.last_input = now;
        }
        held.expire(start + MAX_BORROW_DURATION);
        assert_eq!(held.phase, Phase::Draining);

        // Busy-target activation stays bounded by MAX_BORROW_DURATION, not
        // MAX_IDLE_GAP, until validation confirms the target is Holding.
        let mut acquiring = loan(start);
        acquiring.phase = Phase::Acquiring;
        acquiring.expire(start + MAX_IDLE_GAP + Duration::from_millis(100));
        assert_eq!(acquiring.phase, Phase::Acquiring);
        acquiring.expire(start + MAX_BORROW_DURATION);
        assert_eq!(acquiring.phase, Phase::Draining);
    }

    /// A window `TARGET`'s program opens for what a drag carries.
    const PICTURE: Window = Window { id: 104, pid: 10 };

    fn dragging(start: Instant, length: Duration) -> Loan {
        let mut held = loan(start);
        held.busy = true;
        assert!(held.begin_drag(start, length));
        held
    }

    #[test]
    fn a_drag_survives_the_window_its_own_program_opens_for_it() {
        let start = Instant::now();
        // Without a drag, a new window of the target still needs fresh proof.
        let mut held = loan(start);
        held.observe(Event::Open(PICTURE), 1);
        assert_eq!(held.ticket, 0);

        let mut held = dragging(start, Duration::from_millis(500));
        let shown = [
            Event::Open(PICTURE),
            Event::Configure(PICTURE),
            Event::Close(PICTURE),
        ];
        for (event, epoch) in shown.into_iter().zip(1..) {
            held.observe(event, epoch);
            assert_eq!(held.ticket, epoch, "{event:?}");
        }
        assert_eq!(held.phase, Phase::Holding);
        assert!(held.owner.stopped.get().is_none());

        // Once the button is up, the next window is news again.
        held.end_drag(start);
        held.observe(Event::Open(PICTURE), 4);
        assert_eq!(held.ticket, 3);
    }

    #[test]
    fn a_drag_is_still_cut_by_every_real_interruption() {
        let start = Instant::now();
        let length = Duration::from_millis(500);
        for event in [
            Event::Focus(PRIOR),
            Event::Focus(PICTURE),
            Event::Focus(Window { id: 99, pid: 99 }),
            Event::Modal(TARGET),
            Event::Modal(PICTURE),
            Event::Menu(TARGET, true),
            Event::Menu(PICTURE, true),
            Event::Close(TARGET),
            Event::Disconnected,
        ] {
            let mut held = dragging(start, length);
            held.observe(event, 1);
            assert_eq!(held.phase, Phase::Draining, "{event:?}");
            assert_eq!(held.ticket, 0, "{event:?}");
        }
        // An unidentified or reopened window proves nothing about the target.
        for event in [
            Event::Open(TARGET),
            Event::Open(Window { id: 0, ..TARGET }),
            Event::Configure(TARGET),
            Event::Focus(Window::default()),
            Event::Menu(Window::default(), true),
        ] {
            let mut held = dragging(start, length);
            held.observe(event, 1);
            assert_eq!(held.ticket, 0, "{event:?}");
        }
    }

    #[test]
    fn a_drag_extends_the_wall_by_its_own_length_only() {
        let start = Instant::now();
        let length = Duration::from_secs(5);
        let mut held = dragging(start, length);
        held.expire(start + length);
        assert_eq!(held.phase, Phase::Holding);
        held.expire(start + length + MAX_BORROW_DURATION);
        assert_eq!(held.phase, Phase::Draining);
        assert_eq!(
            held.owner.stopped.get().copied(),
            Some("borrowed focus expired")
        );

        // The rest of the action keeps the budget it had before the press.
        let spent = Duration::from_millis(700);
        let mut held = loan(start);
        held.busy = true;
        assert!(held.begin_drag(start + spent, length));
        held.end_drag(start + spent + length);
        let end = start + length + MAX_BORROW_DURATION;
        assert_eq!(held.deadline(), Some(end));
        held.expire(end - Duration::from_nanos(1));
        assert_eq!(held.phase, Phase::Holding);
        held.expire(end);
        assert_eq!(held.phase, Phase::Draining);
    }

    #[test]
    fn a_drag_never_revives_a_loan_that_has_ended() {
        let start = Instant::now();
        let length = Duration::from_secs(5);
        let mut expired = loan(start);
        expired.busy = true;
        assert!(!expired.begin_drag(start + MAX_BORROW_DURATION, length));
        assert_eq!(expired.phase, Phase::Draining);
        let mut cut = loan(start);
        cut.observe(Event::Focus(PRIOR), 1);
        assert!(!cut.begin_drag(start, length));
        let mut acquiring = loan(start);
        acquiring.phase = Phase::Acquiring;
        assert!(!acquiring.begin_drag(start, length));
        for held in [expired, cut, acquiring] {
            assert!(held.drag.is_none());
        }
    }

    #[test]
    fn loss_then_recovery_never_rearms_the_request() {
        for event in [
            Event::Focus(PRIOR),
            Event::Modal(TARGET),
            Event::Modal(Window { pid: 0, ..TARGET }),
            Event::Menu(TARGET, true),
            Event::Menu(Window { pid: 0, ..TARGET }, true),
            Event::Disconnected,
        ] {
            let mut held = loan(Instant::now());
            held.observe(event, 1);
            held.observe(Event::Focus(TARGET), 2);
            assert!(held.owner.stopped.get().is_some(), "{event:?}");
            assert_eq!(held.phase, Phase::Draining);
        }
    }

    #[test]
    fn a_closed_target_interrupts_its_loan_but_not_the_request() {
        let hub = DesktopState::default();
        let held = loan(Instant::now());
        let owner = held.owner.clone();
        hub.lock().loan = Some(held);
        hub.publish(Event::Close(TARGET));
        hub.publish(Event::Focus(PRIOR));
        assert!(owner.stopped.get().is_none());
        let mut held = hub.lock().loan.take().unwrap();
        assert_eq!(held.phase, Phase::Draining);
        assert_eq!(held.release, Release::Interrupted);
        held.expire(Instant::now() + MAX_BORROW_DURATION);
        assert!(owner.stopped.get().is_none());
        assert!(held.watch_handback(&hub.lock(), 0, Box::new(|_| Ok(()))));
    }

    #[test]
    fn close_matching_requires_nonzero_id_and_compatible_pid() {
        let unrelated = Window { pid: 99, id: 100 };
        let third = Window { pid: 99, id: 101 };
        let zero_id_other = Window { pid: 99, id: 0 };
        let zero_id_same = Window { id: 0, ..TARGET };
        let mismatched_pid = Window { pid: 99, ..TARGET };

        for target in [TARGET, Window { id: 0, ..TARGET }] {
            for close in [unrelated, zero_id_other, zero_id_same, mismatched_pid] {
                let mut held = loan(Instant::now());
                held.target = target;
                held.observe(Event::Close(close), 1);
                assert_eq!(held.phase, Phase::Holding, "{target:?} vs {close:?}");
                assert_eq!(held.release, Release::Request, "{target:?} vs {close:?}");
                if close == zero_id_same || (close == mismatched_pid && target.id != 0) {
                    assert_eq!(held.ticket, 0, "{target:?} vs {close:?}");
                } else {
                    assert_eq!(held.ticket, 1, "{target:?} vs {close:?}");
                }
                assert!(
                    held.owner.stopped.get().is_none(),
                    "{target:?} vs {close:?}"
                );
            }
        }

        // An unrelated close leaves the loan intact so a later focus move still revokes.
        let mut held = loan(Instant::now());
        held.observe(Event::Close(unrelated), 1);
        assert_eq!(held.phase, Phase::Holding);
        held.observe(Event::Focus(third), 2);
        assert_eq!(held.phase, Phase::Draining);
        assert!(held.owner.stopped.get().is_some());

        // A zero-ID close on target.pid clears cached focus without advancing
        // the ticket, and a later matching focus cannot repair it.
        let hub = DesktopState::default();
        hub.publish(Event::Focus(TARGET));
        let mut held = loan(Instant::now());
        held.ticket = 1;
        hub.lock().loan = Some(held);
        hub.publish(Event::Close(zero_id_same));
        let snap = hub.snapshot();
        assert_eq!(snap.focus, None);
        assert_eq!(snap.epoch, 2);
        assert_eq!(hub.lock().loan.as_ref().unwrap().ticket, 1);
        hub.publish(Event::Focus(TARGET));
        assert_eq!(hub.snapshot().epoch, 3);
        assert_eq!(hub.lock().loan.as_ref().unwrap().ticket, 1);

        // A sibling nonzero-ID close on target.pid preserves cached focus and
        // advances the ticket so Dispatch::permit does not revoke the loan.
        let sibling = Window {
            id: TARGET.id + 1,
            pid: TARGET.pid,
        };
        let hub = DesktopState::default();
        hub.publish(Event::Focus(TARGET));
        let mut held = loan(Instant::now());
        held.ticket = 1;
        hub.lock().loan = Some(held);
        hub.publish(Event::Close(sibling));
        let snap = hub.snapshot();
        assert_eq!(snap.focus, Some(TARGET));
        assert_eq!(snap.epoch, 2);
        {
            let state = hub.lock();
            let held = state.loan.as_ref().unwrap();
            assert_eq!(held.phase, Phase::Holding);
            assert_eq!(held.release, Release::Request);
            assert_eq!(held.ticket, 2);
            assert!(held.owner.stopped.get().is_none());
        }

        // Missing PID on a matching nonzero id still interrupts a held loan,
        // and immediately revokes an acquiring loan without advancing ticket.
        let missing_pid = Window { pid: 0, ..TARGET };
        let mut held = loan(Instant::now());
        held.observe(Event::Close(missing_pid), 1);
        assert_eq!(held.phase, Phase::Draining);
        assert_eq!(held.release, Release::Interrupted);
        assert_eq!(held.ticket, 0);
        assert!(held.owner.stopped.get().is_none());

        for close in [TARGET, missing_pid] {
            let mut acquiring = loan(Instant::now());
            acquiring.phase = Phase::Acquiring;
            acquiring.observe(Event::Close(close), 1);
            assert_eq!(acquiring.phase, Phase::Draining, "{close:?}");
            assert_eq!(acquiring.release, Release::Interrupted, "{close:?}");
            assert_eq!(acquiring.ticket, 0, "{close:?}");
            assert_eq!(
                acquiring.owner.stopped.get().copied(),
                Some("target closed"),
                "{close:?}"
            );
        }
    }

    #[test]
    fn repaint_is_only_a_wake_and_unrelated_events_cannot_refresh_stale_proof() {
        let hub = DesktopState::default();
        hub.lock().loan = Some(loan(Instant::now()));
        hub.publish(Event::Paint(TARGET.id));
        hub.publish(Event::Cursor);
        assert_eq!(hub.snapshot().epoch, 0);
        assert_eq!(hub.snapshot().sequence, 2);
        assert!(hub.change_since(0, Instant::now(), TARGET.pid).is_none());
        hub.publish(Event::Configure(TARGET));
        hub.publish(Event::Focus(TARGET));
        let state = hub.lock();
        assert_eq!(state.view.epoch, 2);
        assert_eq!(state.loan.as_ref().unwrap().ticket, 0);
    }

    #[test]
    fn a_cleared_selection_or_unknown_menu_needs_new_native_proof() {
        for change in [
            Event::Focus(Window::default()),
            Event::Modal(Window::default()),
            Event::Menu(Window::default(), true),
        ] {
            let mut held = loan(Instant::now());
            held.observe(change, 1);
            held.observe(Event::Focus(TARGET), 2);
            assert_eq!(held.ticket, 0, "{change:?}");
            assert_eq!(held.phase, Phase::Holding);
        }
    }

    #[test]
    fn matching_focus_requires_new_native_evidence() {
        let hub = DesktopState::default();
        hub.publish(Event::Focus(PRIOR));
        assert!(!hub.confirm(Instant::now(), || false));
        let mut samples = 0;
        let matches = hub.confirm(Instant::now() + Duration::from_secs(1), || {
            samples += 1;
            match samples {
                1 => hub.publish(Event::Focus(TARGET)),
                2 => hub.publish(Event::Focus(PRIOR)),
                _ => return hub.snapshot().focus == Some(PRIOR),
            }
            false
        });
        assert!(matches);
        assert_eq!(samples, 3);
    }

    #[test]
    fn confirmation_filters_preexisting_and_wrong_notifications() {
        let hub = DesktopState::default();
        hub.publish(Event::Focus(PRIOR));
        let before = hub.snapshot();
        for event in [Event::Paint(PRIOR.id), Event::Focus(TARGET)] {
            hub.publish(event);
            let end = Instant::now() + Duration::from_millis(5);
            assert!(!hub.confirm_focus(before, PRIOR, end, || {
                assert!(Instant::now() >= end, "only the final readback was due");
                false
            }));
        }
        hub.publish(Event::Focus(PRIOR));
        let mut samples = 0;
        assert!(hub.confirm_focus(
            before,
            PRIOR,
            Instant::now() + Duration::from_secs(1),
            || {
                samples += 1;
                true
            }
        ));
        assert_eq!(samples, 1);
    }

    #[test]
    fn passive_guard_cannot_follow_a_user_or_reclaim_a_superseded_lane() {
        let start = Instant::now();
        let hub = DesktopState::default();
        let mut passive = loan(start);
        passive.mode = Mode::Background;
        let owner = passive.owner.clone();
        hub.lock().loan = Some(passive);
        hub.finish(&owner);
        // A request queued at 200 ms and delivered at 260 ms must
        // still be covered. No further input is authorized.
        assert_eq!(
            hub.lock().loan.as_ref().unwrap().phase,
            Phase::Watching(start + Duration::from_millis(320))
        );
        assert!(owner.stopped.get().is_some());
        hub.publish(Event::Open(TARGET));
        assert_eq!(
            hub.lock().loan.as_ref().unwrap().phase,
            Phase::Watching(start + Duration::from_millis(900))
        );
        hub.publish(Event::Focus(Window { pid: 99, id: 100 }));
        hub.publish(Event::Focus(TARGET));
        {
            let state = hub.lock();
            let l = state.loan.as_ref().unwrap();
            assert_eq!(l.release, Release::LateReaction);
            assert!(matches!(l.phase, Phase::Watching(end) if end <= Instant::now()));
            assert!(l.call.is_none());
        }
        hub.supersede();
        hub.publish(Event::Focus(TARGET));
        assert!(hub.lock().loan.is_none());
    }

    #[test]
    fn handback_replays_selection_and_never_renews_from_a_later_mapping() {
        let hub = DesktopState::default();
        let mut held = loan(Instant::now());
        let owner = held.owner.clone();
        let check = || -> OnDialog { Box::new(|_| panic!("retired check ran")) };
        hub.publish(Event::Focus(PRIOR));
        let event_time = hub.lock().changes[0].1;
        // An ongoing handoff between steps is not a completed request.
        assert!(!held.watch_handback(&hub.lock(), 0, check()));
        owner.stopped.set("borrowed focus expired").unwrap();
        assert!(
            !held.watch_handback(&hub.lock(), 1, check()),
            "stale confirmation"
        );
        assert!(held.watch_handback(&hub.lock(), 0, check()));
        assert!(held.call.is_none());
        hub.lock().loan = Some(held);
        hub.publish(Event::Open(TARGET));
        hub.finish(&owner);
        assert!(!borrowed(&hub));
        assert_eq!(
            hub.lock().loan.as_ref().unwrap().phase,
            Phase::Watching(event_time + HANDOFF_GRACE)
        );

        // A selection between readback and the callback's return retires
        // the guard, even if an owned dialog subsequently becomes active.
        let mut held = hub.lock().loan.take().unwrap();
        hub.publish(Event::Focus(Window { pid: 99, id: 3 }));
        hub.publish(Event::Focus(Window { id: 9, ..TARGET }));
        assert!(held.watch_handback(&hub.lock(), 0, check()));
        assert!(matches!(held.phase, Phase::Watching(end) if end <= Instant::now()));
        assert!(held.call.is_none());
        for _ in 0..128 {
            hub.publish(Event::WindowList);
        }
        hub.publish(Event::Focus(PRIOR));
        assert!(!held.watch_handback(&hub.lock(), 0, check()), "journal gap");
    }

    #[test]
    fn a_cleared_selection_can_settle_but_cannot_confirm_a_late_dialog() {
        let hub = DesktopState::default();
        let dialog = Window { id: 9, ..TARGET };
        let mut held = loan(Instant::now());
        held.phase = Phase::Restoring;
        held.release = Release::LateModal(dialog);
        hub.lock().loan = Some(held);
        hub.publish(Event::Focus(dialog));
        hub.publish(Event::Focus(Window::default()));
        hub.publish(Event::WindowList);
        assert_eq!(hub.late_dialog_selected(dialog), None);
        hub.publish(Event::Focus(dialog));
        assert_eq!(hub.late_dialog_selected(dialog), Some(true));
    }

    #[test]
    fn a_retired_correction_stays_retired_on_return_to_the_same_dialog() {
        let hub = DesktopState::default();
        let dialog = Window { id: 9, ..TARGET };
        for event in [
            Event::Focus(PRIOR),
            Event::Focus(Window { pid: 99, id: 3 }),
            Event::Close(Window { pid: 0, ..dialog }),
            Event::Close(TARGET),
            Event::Close(PRIOR),
            Event::Menu(TARGET, true),
            Event::Disconnected,
        ] {
            let mut held = loan(Instant::now());
            held.phase = Phase::Restoring;
            held.release = Release::LateModal(dialog);
            hub.lock().loan = Some(held);
            hub.publish(Event::Focus(dialog));
            hub.publish(event);
            hub.publish(Event::Focus(dialog));
            assert_eq!(hub.late_dialog_selected(dialog), Some(false), "{event:?}");
        }
    }

    #[test]
    fn final_popup_guard_never_restarts_a_clock() {
        let hub = DesktopState::default();
        let start = Instant::now();
        let mut held = loan(start);
        let limit = start + MAX_BORROW_DURATION;
        held.last_input = limit - Duration::from_millis(10);
        hub.lock().loan = Some(held);
        assert_eq!(hub.guard_until(Duration::from_millis(100)), limit);
        hub.lock().loan.as_mut().unwrap().last_input = start;
        assert_eq!(
            hub.guard_until(Duration::from_secs(10)),
            start + MAX_IDLE_GAP
        );
    }

    // Exercises the real process-wide lane and timer. Keep these scenarios
    // in one test so concurrent test workers cannot share a synthetic desktop.
    #[tokio::test]
    async fn timer_drop_and_native_drain_are_independent_of_the_caller() {
        use tokio::sync::oneshot;

        // Switching the same target to direct delivery must first drain the
        // protected worker, including a release left to a recovery thread.
        let restored = Arc::new(AtomicBool::new(false));
        let flag = restored.clone();
        request(async {
            let worker = Worker::begin(TARGET, PRIOR, Mode::Borrowed, move |_| {
                assert!(!flag.swap(true, Ordering::SeqCst));
                Ok(())
            })
            .unwrap();
            worker.checked(desktop().snapshot().epoch).unwrap();
            let release = Dispatch::current().pending_release().unwrap();
            drop(worker);
            DesktopMode::Foreground
                .scope(async {
                    let direct = Dispatch::current();
                    let prepare = direct.prepare(TARGET, true);
                    tokio::pin!(prepare);
                    tokio::select! {
                        biased;
                        _ = &mut prepare => panic!("direct input before button up"),
                        _ = tokio::task::yield_now() => {}
                    }
                    assert!(!restored.load(Ordering::SeqCst));
                    drop(release);
                    assert!(prepare.await.unwrap().is_none());
                    assert!(restored.load(Ordering::SeqCst));
                    direct.start_action(TARGET);
                    direct.admit().unwrap();
                    assert!(direct.prepare(TARGET, true).await.unwrap().is_none());
                    direct.start_action(TARGET);
                    direct.admit().unwrap();
                })
                .await;
        })
        .await
        .unwrap();

        request(async {
            let context = Dispatch::current();
            context.action_failed();
            context.check().expect("preflight refusal may be recovered");
            let worker = Worker::begin(TARGET, PRIOR, Mode::Borrowed, |_| Ok(())).unwrap();
            worker.checked(desktop().snapshot().epoch).unwrap();
            let last = desktop().lock().loan.as_ref().unwrap().last_input;
            worker.run(|| Ok(())).unwrap();
            assert_eq!(desktop().lock().loan.as_ref().unwrap().last_input, last);
            drop(worker);
            context.action_failed();
            assert!(
                context.check().is_err(),
                "guarded action must latch an error"
            );
        })
        .await
        .unwrap();

        let (tx, rx) = oneshot::channel();
        request(async {
            let worker = Worker::begin(TARGET, PRIOR, Mode::Borrowed, move |_| {
                tx.send(Instant::now()).unwrap();
                Ok(())
            })
            .unwrap();
            worker.checked(desktop().snapshot().epoch).unwrap();
            let before = Instant::now();
            Dispatch::current().admit().unwrap();
            drop(worker);
            let restored = tokio::time::timeout(Duration::from_secs(1), rx)
                .await
                .unwrap()
                .unwrap();
            assert!(restored >= before + MAX_IDLE_GAP);
            assert!(Dispatch::current().admit().is_err());
        })
        .await
        .unwrap();

        request(async {
            let worker = Worker::begin(TARGET, PRIOR, Mode::Borrowed, |_| Ok(())).unwrap();
            worker.checked(desktop().snapshot().epoch).unwrap();
            worker
                .run(|| {
                    std::thread::sleep(Duration::from_millis(200));
                    Ok(())
                })
                .unwrap();
            drop(worker);
            tokio::time::sleep(Duration::from_millis(100)).await;
            Dispatch::current()
                .check()
                .expect("a borrowed idle gap starts when its worker ends");
            let next = Worker::begin(TARGET, PRIOR, Mode::Borrowed, |_| Ok(())).map(|w| w.first);
            assert!(matches!(next, Ok(false)), "{next:?}");
        })
        .await
        .unwrap();

        request(async {
            let worker = Worker::begin(TARGET, PRIOR, Mode::Borrowed, |_| Ok(())).unwrap();
            worker.checked(desktop().snapshot().epoch).unwrap();
            worker
                .run(|| {
                    std::thread::sleep(MAX_IDLE_GAP + Duration::from_millis(50));
                    Ok(())
                })
                .unwrap();
            drop(worker);
            tokio::time::sleep(Duration::from_millis(100)).await;
            Dispatch::current()
                .check()
                .expect("a busy worker pauses the borrowed idle clock");
            let next = Worker::begin(TARGET, PRIOR, Mode::Borrowed, |_| Ok(())).map(|w| w.first);
            assert!(matches!(next, Ok(false)), "{next:?}");
        })
        .await
        .unwrap();

        // A drag past the wall whose target shows a window for what it
        // carries. Admission holds to the end, and the action after it too.
        request(async {
            let worker = Worker::begin(TARGET, PRIOR, Mode::Borrowed, |_| Ok(())).unwrap();
            worker.checked(desktop().snapshot().epoch).unwrap();
            worker
                .run(|| {
                    let dispatch = Dispatch::current();
                    let started = Instant::now();
                    let length = MAX_BORROW_DURATION + Duration::from_millis(200);
                    let held = dispatch.drag(length);
                    dispatch.admit()?;
                    desktop().publish(Event::Open(PICTURE));
                    while started.elapsed() < length {
                        dispatch.admit()?;
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    drop(held);
                    desktop().publish(Event::Close(PICTURE));
                    dispatch.admit()
                })
                .expect("the drag was cut short");
            // The user takes another window while the button is down.
            let error = worker
                .run(|| {
                    let dispatch = Dispatch::current();
                    let _held = dispatch.drag(Duration::from_secs(5));
                    dispatch.admit()?;
                    desktop().publish(Event::Focus(PRIOR));
                    dispatch.admit()
                })
                .unwrap_err();
            assert!(error.to_string().contains(FOCUS_MOVED), "{error:#}");
        })
        .await
        .unwrap();

        // So does a request that is cancelled.
        request(async {
            let worker = Worker::begin(TARGET, PRIOR, Mode::Borrowed, |_| Ok(())).unwrap();
            worker.checked(desktop().snapshot().epoch).unwrap();
            let dispatch = Dispatch::current();
            let _held = dispatch.drag(Duration::from_secs(5));
            dispatch.admit().unwrap();
            dispatch.interrupt("request ended");
            assert!(dispatch.admit().is_err());
        })
        .await
        .unwrap();

        let restored = Arc::new(AtomicBool::new(false));
        let flag = restored.clone();
        let (send, recv) = oneshot::channel();
        let caller = tokio::spawn(request(async move {
            let worker = Worker::begin(TARGET, PRIOR, Mode::Borrowed, move |_| {
                flag.store(true, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
            worker.checked(desktop().snapshot().epoch).unwrap();
            send.send((Dispatch::current(), worker)).ok().unwrap();
            std::future::pending::<()>().await
        }));
        let (ctx, worker) = recv.await.unwrap();
        let release = ctx.pending_release().expect("worker owes button up");
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        assert!(ctx.admit().is_err());
        assert!(!restored.load(Ordering::SeqCst));
        drop(worker);
        let drain = desktop().drain_cancelled();
        tokio::pin!(drain);
        tokio::select! {
            biased;
            _ = &mut drain => panic!("acknowledged cancellation before button up"),
            _ = tokio::task::yield_now() => {}
        }
        assert!(!restored.load(Ordering::SeqCst));
        drop(release);
        drain.await.unwrap();
        assert!(restored.load(Ordering::SeqCst));

        let result = request(async {
            let worker =
                Worker::begin(TARGET, PRIOR, Mode::Active, |_| bail!("no matching event")).unwrap();
            worker.checked(desktop().snapshot().epoch).unwrap();
            desktop().publish(Event::Configure(TARGET));
            assert!(Dispatch::current().admit().is_err());
            desktop().publish(Event::Focus(TARGET));
            assert!(Dispatch::current().admit().is_err());
        })
        .await;
        let error = result.unwrap_err();
        assert!(error.to_string().contains("no matching event"));
        assert!(matches!(
            error.downcast_ref::<FocusCleanupError>(),
            Some(FocusCleanupError::Restore(_))
        ));

        let other = Window { id: 6, ..TARGET };
        request(async {
            let worker = Worker::begin(TARGET, PRIOR, Mode::Background, |_| Ok(())).unwrap();
            worker.checked(desktop().snapshot().epoch).unwrap();
            worker.run(|| Ok(())).unwrap();
            drop(worker);
            desktop().publish(Event::Close(TARGET));
            Dispatch::current().prepare(other, false).await.unwrap();
            let worker = Worker::begin(other, PRIOR, Mode::Background, |_| Ok(())).unwrap();
            desktop().publish(Event::Close(other));
            assert!(worker.checked(desktop().snapshot().epoch).is_err());
            assert!(Dispatch::current().check().is_err());
        })
        .await
        .unwrap();

        request(async {
            let worker = Worker::begin(TARGET, PRIOR, Mode::Background, |_| Ok(())).unwrap();
            worker.checked(desktop().snapshot().epoch).unwrap();
            let error = worker
                .run(|| {
                    desktop().publish(Event::Close(TARGET));
                    Dispatch::current().admit()
                })
                .unwrap_err();
            assert_eq!(error.to_string(), "input interrupted: target closed");
        })
        .await
        .unwrap();

        // Holding + busy + Close: check() called before worker.checked() reports "target closed",
        // and limit() short-circuits immediately while the worker is still active.
        request(async {
            let worker = Worker::begin(TARGET, PRIOR, Mode::Background, |_| Ok(())).unwrap();
            worker.checked(desktop().snapshot().epoch).unwrap();
            desktop().publish(Event::Close(TARGET));
            assert!(desktop()
                .lock()
                .loan
                .as_ref()
                .unwrap()
                .owner
                .stopped
                .get()
                .is_none());
            let far = Instant::now() + Duration::from_secs(10);
            let limit = Dispatch::current().limit(far);
            assert!(limit < far && limit <= Instant::now());
            let err = Dispatch::current().check().unwrap_err();
            assert!(err.to_string().contains("target closed"), "{err:#}");
            let err = worker.checked(desktop().snapshot().epoch).unwrap_err();
            assert!(err.to_string().contains("target closed"), "{err:#}");
            drop(worker);
        })
        .await
        .unwrap();

        // Holding + busy + Close: admit() and worker.run() report "target closed".
        request(async {
            let worker = Worker::begin(TARGET, PRIOR, Mode::Background, |_| Ok(())).unwrap();
            worker.checked(desktop().snapshot().epoch).unwrap();
            desktop().publish(Event::Close(TARGET));
            let err = Dispatch::current().admit().unwrap_err();
            assert!(err.to_string().contains("target closed"), "{err:#}");
            drop(worker);
        })
        .await
        .unwrap();

        request(async {
            let worker = Worker::begin(TARGET, PRIOR, Mode::Background, |_| Ok(())).unwrap();
            worker.checked(desktop().snapshot().epoch).unwrap();
            desktop().publish(Event::Close(TARGET));
            let err = worker
                .run(|| -> Result<()> { panic!("body ran") })
                .unwrap_err();
            assert!(err.to_string().contains("target closed"), "{err:#}");
            drop(worker);
        })
        .await
        .unwrap();

        // Acquiring + Close immediately latches owner.stopped and short-circuits limit().
        request(async {
            let worker = Worker::begin(TARGET, PRIOR, Mode::Background, |_| Ok(())).unwrap();
            desktop().publish(Event::Close(TARGET));
            assert_eq!(
                desktop()
                    .lock()
                    .loan
                    .as_ref()
                    .unwrap()
                    .owner
                    .stopped
                    .get()
                    .copied(),
                Some("target closed")
            );
            let far = Instant::now() + Duration::from_secs(10);
            let limit = Dispatch::current().limit(far);
            assert!(limit < far && limit <= Instant::now());
            drop(worker);
        })
        .await
        .unwrap();

        // Holding + busy + Close followed by drop(worker) without check/admit
        // leaves the request alive for the next target.
        request(async {
            let worker = Worker::begin(TARGET, PRIOR, Mode::Background, |_| Ok(())).unwrap();
            worker.checked(desktop().snapshot().epoch).unwrap();
            desktop().publish(Event::Close(TARGET));
            assert!(desktop()
                .lock()
                .loan
                .as_ref()
                .unwrap()
                .owner
                .stopped
                .get()
                .is_none());
            drop(worker);
            Dispatch::current().prepare(other, false).await.unwrap();
        })
        .await
        .unwrap();

        // prepare(other, true) drains a Borrowed loan whose watch_handback armed
        // mid-request after Close.
        let (tx, rx) = oneshot::channel();
        request(async {
            let worker =
                Worker::begin_with_modal_guard(TARGET, PRIOR, Mode::Borrowed, move |release| {
                    desktop().publish(Event::Focus(PRIOR));
                    tx.send(release).unwrap();
                    Ok(Some(Box::new(|_| panic!("drained handback check ran"))))
                })
                .unwrap();
            worker.checked(desktop().snapshot().epoch).unwrap();
            drop(worker);
            desktop().publish(Event::Close(TARGET));
            let release = tokio::time::timeout(Duration::from_secs(1), rx)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(release, Release::Interrupted);
            loop {
                let notified = desktop().wake.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let phase = desktop().lock().loan.as_ref().map(|l| l.phase);
                if matches!(phase, Some(Phase::Watching(_))) {
                    break;
                }
                assert!(
                    phase.is_some(),
                    "expected handback guard to arm before draining"
                );
                tokio::time::timeout(Duration::from_secs(1), notified)
                    .await
                    .unwrap();
            }
            Dispatch::current().prepare(other, true).await.unwrap();
            assert!(desktop().lock().loan.is_none());
            assert!(Dispatch::current().check().is_ok());
        })
        .await
        .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn pending_release_is_not_a_drained_restore_error() {
        let hub = DesktopState::default();
        let mut held = loan(Instant::now());
        held.phase = Phase::Draining;
        held.releases = 1;
        let owner = held.owner.clone();
        hub.lock().loan = Some(held);
        let error = hub.drain(&owner).await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<FocusCleanupError>(),
            Some(FocusCleanupError::Pending)
        ));
        assert_eq!(hub.lock().loan.as_ref().unwrap().releases, 1);
    }

    #[test]
    fn self_activated_followup_only_allows_guarded_target_focus_loss() {
        const THIRD: u64 = 300;
        let moved = Some(FOCUS_MOVED);
        let follows = |stopped, alive, front, focus: u64, menu: bool| {
            let window = |id| Window { pid: 0, id };
            let seen = DesktopSnapshot {
                focus: (focus != 0).then(|| window(focus)),
                menu: menu.then(|| window(TARGET.id)),
                ..Default::default()
            };
            self_activated(stopped, alive, front, &seen, TARGET.id, PRIOR.id)
        };
        let (target, prior) = (TARGET.id, PRIOR.id);
        assert!(follows(moved, true, target, target, false));
        assert!(
            follows(moved, true, prior, target, false),
            "the prior kept the live front while the target announced itself"
        );
        for (alive, front, focus, menu, why) in [
            (true, THIRD, target, false, "a third window in front"),
            (true, prior, THIRD, false, "a third window with the focus"),
            (true, 0, target, false, "no window in front"),
            (true, target, 0, false, "no window with the focus"),
            (false, target, target, false, "a closed or covered target"),
            (true, target, target, true, "an open menu"),
        ] {
            assert!(!follows(moved, alive, front, focus, menu), "{why}");
        }
        for other in [
            Some("request interrupted"),
            Some("target opened a modal window"),
            Some("target opened a menu"),
            Some("target closed"),
            Some("desktop event stream disconnected"),
            None,
        ] {
            assert!(!follows(other, true, target, target, false), "{other:?}");
        }
    }
}

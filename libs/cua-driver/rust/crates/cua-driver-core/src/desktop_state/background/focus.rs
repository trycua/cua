// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A request can retain one focus loan between native calls. A single
//! deadline worker owns restoration, including on cancellation and unwind.
//! No focus token comes from arguments, session labels or a preview frame.

use super::{desktop, BackgroundMachine, DesktopMode, Dispatch, Event, Window};
use crate::tool::DesktopLease;
use anyhow::{bail, ensure, Result};
use std::future::Future;
use std::sync::{Arc, OnceLock};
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
pub(super) const FOCUS_MOVED: &str = "focus moved away from the guarded window";

#[derive(Default)]
pub(in crate::desktop_state) struct Owner {
    // A direct request never attaches to the focus lane. Finishing it seals
    // the slot with None so a late blocking task cannot acquire a loan.
    lane: OnceLock<Option<&'static BackgroundMachine>>,
    stopped: OnceLock<&'static str>,
    failure: OnceLock<FocusCleanupError>,
}

impl Owner {
    fn check(self: &Arc<Self>, mode: DesktopMode) -> Result<()> {
        if mode == DesktopMode::Background {
            if let Some(Some(hub)) = self.lane.get() {
                if let Some(loan) = hub
                    .lock()
                    .loan
                    .as_mut()
                    .filter(|l| Arc::ptr_eq(self, &l.owner))
                {
                    loan.check_worker(Instant::now());
                }
            }
        }
        if let Some(why) = self.stopped.get() {
            bail!("input interrupted: {why}");
        }
        Ok(())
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
    restore: Option<Restore>,
    release: Release,
}

impl Loan {
    fn deadline(&self) -> Option<Instant> {
        if let Phase::Watching(end) = self.phase {
            return Some(end);
        }
        (self.mode == Mode::Borrowed).then(|| {
            let wall = self.started + MAX_BORROW_DURATION;
            if self.phase == Phase::Acquiring || self.busy {
                wall
            } else {
                wall.min(self.last_input.max(self.ended) + MAX_IDLE_GAP)
            }
        })
    }

    fn revoke(&mut self, why: &'static str) {
        if self.release == Release::Request {
            self.release = Release::Interrupted;
        }
        self.owner.stopped.get_or_init(|| why);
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
    fn watch_handback(&mut self, state: &super::State, before: u64, check: OnDialog) -> bool {
        if self.mode != Mode::Borrowed
            || (self.owner.stopped.get().is_none() && self.release != Release::Interrupted)
            || self.prior.pid == 0
            || self.prior.pid == self.target.pid
            || state.view.epoch - before > state.changes.len() as u64
        {
            return false;
        }
        let mut events = state
            .changes
            .iter()
            .skip_while(|(epoch, _, _)| *epoch <= before);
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
        // The first dialog can still be waiting for native readback.
        // Preserve a switch even if it is over by the next snapshot.
        if let Release::LateModal(dialog) = self.release {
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
            return;
        }
        if matches!(self.phase, Phase::Draining | Phase::Restoring) {
            return;
        }
        let target = self.target;
        let own = |w: Window| w.pid != 0 && w.pid == target.pid;
        if let Phase::Watching(end) = self.phase {
            let now = Instant::now();
            match event {
                _ if now >= end => {}
                Event::Open(w) | Event::Modal(w) if own(w) && self.mode == Mode::Background => {
                    self.phase = Phase::Watching(self.last_input + MAPPING_GUARD);
                }
                Event::Focus(w) if w != self.prior && w != Window::default() => {
                    let dialog = self.mode == Mode::Borrowed;
                    if own(w)
                        && self.prior.pid != w.pid
                        && (!dialog || (w.id != 0 && w.id != target.id))
                    {
                        // If a successor holds the lane, its action wins.
                        if let Some(lease) = DesktopLease::try_claim() {
                            if dialog {
                                self.release = Release::LateModal(w);
                            }
                            self.call = Some(lease);
                            self.phase = Phase::Draining;
                            return;
                        }
                    }
                    self.phase = Phase::Watching(now);
                }
                Event::Disconnected => self.phase = Phase::Watching(now),
                _ => {}
            }
            return;
        }
        // A missing PID cannot hide a menu or modal on the guarded
        // native id. This test can only veto input, never grant it.
        let affects_target = |w: Window| own(w) || (w.id != 0 && w.id == target.id);
        let unchanged = self.ticket + 1 == epoch;
        match event {
            Event::Disconnected => self.revoke("desktop event stream disconnected"),
            Event::Modal(w) if affects_target(w) => self.revoke("target opened a modal window"),
            Event::Menu(w, true) if affects_target(w) => self.revoke("target opened a menu"),
            Event::Close(w) if w.id == target.id => {
                self.release = Release::Interrupted;
                self.yield_focus();
            }
            Event::Focus(w) if w != Window::default() => {
                let expected = if self.mode == Mode::Background {
                    self.prior
                } else {
                    target
                };
                let matches = |want: Window| {
                    (w.id == 0 || w.id == want.id)
                        && (w.pid == 0 || want.pid == 0 || w.pid == want.pid)
                };
                if !matches(expected) && !(self.phase == Phase::Acquiring && matches(self.prior)) {
                    tracing::warn!(
                        ?w,
                        ?expected,
                        prior = ?self.prior,
                        mode = ?self.mode,
                        phase = ?self.phase,
                        "revoking focus loan: focus moved away from guarded window"
                    );
                    self.revoke(FOCUS_MOVED);
                } else if unchanged {
                    self.ticket = epoch;
                }
            }
            // A cleared selection, an unassigned modal/menu or a changed
            // surface needs another native proof before input. A later
            // focus notification cannot repair this ticket.
            Event::Focus(_) => {}
            Event::Modal(w) | Event::Menu(w, true) if w.pid == 0 => {}
            Event::Configure(w) if w.id == target.id => {}
            Event::Open(w) if affects_target(w) => {}
            _ if unchanged => self.ticket = epoch,
            _ => {}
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
        if let Some(why) = owner.stopped.get() {
            bail!("input interrupted: {why}");
        }
        let Some(super::Isolation::Isolated(hub)) = owner
            .lane
            .get()
            .copied()
            .flatten()
            .map(BackgroundMachine::isolation)
        else {
            return Ok(None);
        };
        let limit = tokio::time::Instant::now() + DRAIN_TIMEOUT;
        loop {
            let changed = hub.wake.notified();
            {
                let mut state = hub.lock();
                if let Some(why) = owner.stopped.get() {
                    bail!("input interrupted: {why}");
                }
                let Some(loan) = state.loan.as_mut().filter(|l| Arc::ptr_eq(owner, &l.owner))
                else {
                    return Ok(None);
                };
                loan.expire(Instant::now());
                if self.mode == DesktopMode::Background
                    && loan.phase == Phase::Holding
                    && loan.target == target
                    && foreground == (loan.mode != Mode::Background)
                {
                    ensure!(
                        !loan.busy && loan.releases == 0,
                        "a native worker is still running"
                    );
                    return Ok(loan.call.clone());
                }
                // A target or mode handoff must release the preceding one first.
                loan.yield_focus();
                hub.changed.notify_all();
            }
            tokio::time::timeout_at(limit, changed)
                .await
                .map_err(|_| anyhow::anyhow!("prior desktop action is still draining"))?;
        }
    }

    /// Why this request may send no more input, once it may not.
    pub(super) fn stopped(&self) -> Option<&'static str> {
        self.owner.as_ref()?.stopped.get().copied()
    }

    pub fn interrupt(&self, why: &'static str) {
        if let Some(owner) = &self.owner {
            owner.stopped.get_or_init(|| why);
            if let Some(hub) = owner.lane.get_or_init(|| None) {
                hub.release(owner);
            }
        }
    }

    /// A preflight refusal can be resolved by the caller before a guard
    /// exists (e.g. by resolving a stale element). Once a worker has taken
    /// responsibility for focus, errors are terminal for its owner.
    pub(crate) fn action_failed(&self) {
        if let Some(owner) = &self.owner {
            if let Some(Some(hub)) = owner.lane.get() {
                hub.release(owner);
            }
        }
    }

    /// Transfer a required key/button release into a recovery worker.
    /// Cancellation can revoke input but cannot abandon this obligation.
    pub fn pending_release(&self) -> Option<PendingRelease> {
        let owner = self.owner.as_ref()?;
        let mut state = owner.lane.get()?.as_ref()?.lock();
        let loan = state
            .loan
            .as_mut()
            .filter(|l| l.busy && Arc::ptr_eq(&l.owner, owner))?;
        loan.releases += 1;
        Some(PendingRelease(()))
    }

    /// A native adapter can share its original save/restore transaction
    /// across calls. This observation never substitutes for validation.
    pub fn focus_guard(&self) -> Option<(Mode, Window)> {
        if self.mode == DesktopMode::Foreground {
            return None;
        }
        let owner = self.owner.as_ref()?;
        desktop()
            .lock()
            .loan
            .as_ref()
            .filter(|l| Arc::ptr_eq(owner, &l.owner))
            .map(|l| (l.mode, l.target))
    }

    /// True when an enclosing worker in this dispatch is actively holding a
    /// validated foreground guard on `target_id` (e.g. an element-focus click
    /// fallback running inside an already-guarded foreground keyboard call).
    pub fn has_active_foreground_worker(&self, target_id: u64) -> bool {
        let Some(owner) = self.owner.as_ref() else {
            return false;
        };
        let Some(Some(hub)) = owner.lane.get() else {
            return false;
        };
        hub.lock().loan.as_ref().is_some_and(|l| {
            Arc::ptr_eq(owner, &l.owner)
                && l.busy
                && l.phase == Phase::Holding
                && l.mode != Mode::Background
                && l.target.id == target_id
        })
    }

    /// Check cancellation without extending the native input idle deadline.
    /// An activation can race the deadline worker while still Acquiring.
    pub fn check(&self) -> Result<()> {
        self.owner
            .as_ref()
            .map_or(Ok(()), |owner| owner.check(self.mode))
    }

    /// Optional reads and activation attempts share the hard input budget.
    /// Native releases and restore readback have independent cleanup bounds.
    pub fn limit(&self, deadline: Instant) -> Instant {
        let Some(owner) = &self.owner else {
            return deadline;
        };
        if owner.stopped.get().is_some() {
            return Instant::now().min(deadline);
        }
        if self.mode == DesktopMode::Foreground {
            return deadline;
        }
        desktop()
            .lock()
            .loan
            .as_ref()
            .filter(|l| Arc::ptr_eq(owner, &l.owner))
            .and_then(Loan::deadline)
            .map_or(deadline, |end| end.min(deadline))
    }

    /// Admission of a native send, immediately before handing it to the OS.
    /// A release of a key or button already down must bypass this veto.
    pub fn admit(&self) -> Result<()> {
        self.permit(true)
    }

    fn permit(&self, sending: bool) -> Result<()> {
        if self.mode == DesktopMode::Foreground {
            return self.check();
        }
        let Some(owner) = &self.owner else {
            return Ok(());
        };
        let hub = desktop();
        let mut state = hub.lock();
        let epoch = state.view.epoch;
        let now = Instant::now();
        let state = &mut *state;
        if let Some(loan) = state.loan.as_mut().filter(|l| Arc::ptr_eq(owner, &l.owner)) {
            loan.check_worker(now);
            if loan.phase != Phase::Holding || !loan.busy {
                loan.revoke("no checked worker owns the desktop");
            } else if loan.ticket != epoch {
                let ticket = loan.ticket;
                let recent: Vec<_> = state
                    .changes
                    .iter()
                    .filter(|(ev_epoch, _, _)| *ev_epoch > ticket)
                    .map(|(ev_epoch, _, event)| (*ev_epoch, *event))
                    .collect();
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
            hub.changed.notify_all();
        }
        if let Some(why) = owner.stopped.get() {
            bail!("input interrupted: {why}");
        }
        Ok(())
    }
}

#[must_use]
pub struct PendingRelease(());
impl Drop for PendingRelease {
    fn drop(&mut self) {
        let hub = desktop();
        hub.lock()
            .loan
            .as_mut()
            .expect("release retains loan")
            .releases -= 1;
        hub.changed.notify_all();
    }
}

struct Cancel(Dispatch);
impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.interrupt("request ended");
    }
}

/// Bind direct actions, run_steps, QuickJS and a live plan to the same
/// request. Nested tools and SDK operations never open a second owner.
pub async fn request<F: Future>(future: F) -> Result<F::Output> {
    if Dispatch::current().owner.is_some() {
        return Ok(future.await);
    }
    let owner = Arc::new(Owner::default());
    let context = Dispatch {
        owner: Some(owner.clone()),
        ..Dispatch::current()
    };
    let _cancel = Cancel(context.clone());
    let result = context.clone().scope(future).await;
    if let Some(hub) = owner.lane.get_or_init(|| None) {
        hub.finish(&owner);
        hub.drain(&owner).await?;
    }
    Ok(result)
}

impl BackgroundMachine {
    /// Join only the revoked worker that was still draining when the
    /// caller disconnected. A subsequent request cannot extend this wait.
    pub async fn drain_cancelled(&self) -> Result<()> {
        let current = self
            .lock()
            .loan
            .as_ref()
            .filter(|l| l.owner.stopped.get().is_some() && !matches!(l.phase, Phase::Watching(_)))
            .map(|l| l.owner.clone());
        if let Some(owner) = current {
            self.drain(&owner).await?;
        }
        Ok(())
    }

    async fn drain(&self, owner: &Arc<Owner>) -> Result<()> {
        let end = tokio::time::Instant::now() + DRAIN_TIMEOUT;
        loop {
            let changed = self.wake.notified();
            if !self.lock().loan.as_ref().is_some_and(|l| {
                Arc::ptr_eq(&l.owner, owner) && !matches!(l.phase, Phase::Watching(_))
            }) {
                break;
            }
            // A wedged native call retains the lane. Never admit a
            // successor or claim a successful restore on timeout.
            tokio::time::timeout_at(end, changed)
                .await
                .map_err(|_| FocusCleanupError::Pending)?;
        }
        if let Some(error) = owner.failure.get() {
            return Err(error.clone().into());
        }
        Ok(())
    }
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
        Self::begin_with_modal_guard(target, prior, mode, move |reason| {
            restore(reason).map(|()| None)
        })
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
        let single = context.owner.is_none();
        if context.mode == DesktopMode::Foreground {
            return Self::direct();
        }
        let owner = context.owner.unwrap_or_default();
        let hub = owner
            .lane
            .get_or_init(|| Some(desktop()))
            .ok_or_else(|| anyhow::anyhow!("input interrupted: request ended"))?;
        hub.ensure_timer()?;
        let mut state = hub.lock();
        if let Some(why) = owner.stopped.get() {
            bail!("input interrupted: {why}");
        }
        let first = state.loan.is_none();
        let epoch = state.view.epoch;
        let now = Instant::now();
        if let Some(loan) = state.loan.as_mut() {
            loan.expire(now);
            ensure!(
                Arc::ptr_eq(&owner, &loan.owner)
                    && !loan.busy
                    && loan.releases == 0
                    && loan.phase == Phase::Holding
                    && loan.target == target
                    && (mode == Mode::Background) == (loan.mode == Mode::Background),
                "prior desktop action has not released focus"
            );
            if mode == Mode::Background && loan.prior != prior {
                loan.revoke("the original background focus changed");
                hub.notify();
                bail!("input interrupted: the original background focus changed");
            }
            loan.busy = true;
        } else {
            hub.enter();
            state.loan = Some(Loan {
                owner: owner.clone(),
                target,
                prior,
                mode,
                call: context.call,
                phase: Phase::Acquiring,
                started: now,
                last_input: now,
                ended: now,
                ticket: epoch,
                busy: true,
                releases: 0,
                restore: Some(Box::new(restore)),
                release: Release::Request,
            });
            hub.changed.notify_all();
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
            self.owner.stopped.get_or_init(|| reason);
            return;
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
        let end = Instant::now() + Duration::from_millis(50);
        loop {
            let epoch = desktop().snapshot().epoch;
            read()?;
            match self.checked(epoch) {
                Err(_) if self.owner.stopped.get().is_none() && Instant::now() < end => continue,
                result => return result,
            }
        }
    }

    /// Catch a loss between the native read and sending, even if focus came
    /// back in the meantime. A fresh read can replace a stale geometry proof.
    fn checked(&self, epoch: u64) -> Result<()> {
        let hub = desktop();
        let mut state = hub.lock();
        let current = state.view.epoch;
        let loan = state.loan.as_mut().expect("the worker owns a loan");
        let now = Instant::now();
        loan.check_worker(now);
        if let Some(why) = self.owner.stopped.get() {
            bail!("input interrupted: {why}");
        }
        ensure!(epoch == current, "desktop changed during native validation");
        let acquired = loan.phase == Phase::Acquiring;
        if acquired {
            loan.last_input = now;
        }
        loan.phase = Phase::Holding;
        loan.ticket = epoch;
        if acquired {
            hub.changed.notify_all();
        }
        Ok(())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if self.mode == DesktopMode::Foreground {
            return;
        }
        let hub = desktop();
        let mut state = hub.lock();
        let loan = state.loan.as_mut().expect("drain before release");
        loan.busy = false;
        loan.ended = Instant::now();
        if loan.mode == Mode::Background {
            loan.last_input = Instant::now();
        }
        if loan.phase == Phase::Acquiring || std::thread::panicking() {
            loan.revoke("native action failed");
        } else if self.single {
            loan.yield_focus();
        }
        hub.notify();
        // Non-registry callers have no outer request to join cleanup.
        if self.single {
            drop(
                hub.changed
                    .wait_timeout_while(state, DRAIN_TIMEOUT, |s| {
                        s.loan
                            .as_ref()
                            .is_some_and(|l| Arc::ptr_eq(&self.owner, &l.owner))
                    })
                    .unwrap_or_else(|p| p.into_inner()),
            );
        }
    }
}

impl BackgroundMachine {
    /// Status of a single post-handback correction. An empty selection
    /// requires another notification. A switch retires the claim for good.
    pub fn late_dialog_selected(&self, dialog: Window) -> Option<bool> {
        let state = self.lock();
        if state.loan.as_ref().map(|l| l.release) != Some(Release::LateModal(dialog)) {
            return Some(false);
        }
        state.view.focus.map(|focused| focused == dialog)
    }

    #[cfg(test)]
    fn borrowed(&self) -> bool {
        self.lock()
            .loan
            .as_ref()
            .is_some_and(|l| l.mode == Mode::Borrowed && !matches!(l.phase, Phase::Watching(_)))
    }

    /// Compare a platform's idle clock against our own input when deciding
    /// whether a foreground selection belongs to the user during cleanup.
    /// Includes active guards, whose cleanup can also race an app switch.
    pub fn last_foreground_input(&self) -> Option<Instant> {
        self.lock()
            .loan
            .as_ref()
            .filter(|l| l.mode != Mode::Background)
            .map(|l| l.last_input)
    }

    /// Final native popup checks share the loan's input clock. A toolkit
    /// guard cannot start another interval after a slow worker or extend
    /// either hard deadline. Only the current worker or its restore callback
    /// can use this while it holds the desktop lane.
    pub fn guard_until(&self, interval: Duration) -> Instant {
        let state = self.lock();
        state
            .loan
            .as_ref()
            .and_then(|l| {
                (l.mode == Mode::Borrowed).then(|| {
                    (l.last_input + interval.min(MAX_IDLE_GAP)).min(l.started + MAX_BORROW_DURATION)
                })
            })
            .unwrap_or_else(Instant::now)
    }

    pub(super) fn supersede(&self) {
        let mut state = self.lock();
        if state
            .loan
            .as_ref()
            .is_some_and(|l| matches!(l.phase, Phase::Watching(_)))
        {
            state.loan = None;
            self.notify();
        }
    }

    fn finish(&self, owner: &Arc<Owner>) {
        let mut state = self.lock();
        owner.stopped.get_or_init(|| "request ended");
        if let Some(loan) = state.loan.as_mut().filter(|l| Arc::ptr_eq(&l.owner, owner)) {
            if matches!(loan.phase, Phase::Watching(_)) {
                return;
            }
            if loan.mode == Mode::Background
                && !loan.busy
                && loan.releases == 0
                && loan.phase == Phase::Holding
            {
                loan.watch(loan.last_input + PASSIVE_GUARD);
            } else {
                loan.yield_focus();
            }
            self.notify();
        }
    }

    fn release(&self, owner: &Arc<Owner>) {
        if let Some(loan) = self
            .lock()
            .loan
            .as_mut()
            .filter(|l| Arc::ptr_eq(&l.owner, owner) && !matches!(l.phase, Phase::Watching(_)))
        {
            loan.revoke("request interrupted");
            self.notify();
        }
    }

    fn ensure_timer(&'static self) -> Result<()> {
        static STARTED: OnceLock<Result<(), String>> = OnceLock::new();
        STARTED
            .get_or_init(|| {
                std::thread::Builder::new()
                    .name("cua-focus".into())
                    .spawn(move || self.timer())
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            })
            .clone()
            .map_err(anyhow::Error::msg)
    }

    fn timer(&self) {
        let mut state = self.lock();
        loop {
            if let Some(loan) = state.loan.as_mut() {
                if matches!(loan.phase, Phase::Watching(end) if Instant::now() >= end) {
                    state.loan = None;
                    self.notify();
                    continue;
                }
                loan.expire(Instant::now());
                if loan.phase == Phase::Draining && !loan.busy && loan.releases == 0 {
                    loan.phase = Phase::Restoring;
                    let restore = loan.restore.take();
                    let release = loan.release;
                    let before = state.view.epoch;
                    drop(state);
                    // A native callback can itself wait on desktop events.
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        restore.map_or(Ok(None), |f| f(release))
                    }))
                    .map_err(|_| FocusCleanupError::Panicked)
                    .and_then(|result| {
                        result.map_err(|e| FocusCleanupError::Restore(e.to_string()))
                    });
                    state = self.lock();
                    let mut finished = state.loan.take().unwrap();
                    match result {
                        Ok(Some(check)) => {
                            if finished.watch_handback(&state, before, check) {
                                state.loan = Some(finished);
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            let _ = finished.owner.failure.set(error);
                            let _ = finished
                                .owner
                                .stopped
                                .set("prior focus could not be restored");
                        }
                    }
                    self.notify();
                    continue;
                }
                if loan.phase != Phase::Draining {
                    if let Some(end) = loan.deadline() {
                        let left = end.saturating_duration_since(Instant::now());
                        state = self
                            .changed
                            .wait_timeout(state, left)
                            .unwrap_or_else(|p| p.into_inner())
                            .0;
                        continue;
                    }
                }
            }
            state = self.changed.wait(state).unwrap_or_else(|p| p.into_inner());
        }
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
                assert!(dispatch.background_machine().is_none());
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
                assert!(dispatch.owner.as_ref().unwrap().lane.get().is_none());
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
            .for_tool("click", &serde_json::json!({"delivery_mode":"background"}))
            .run(|| {
                assert!(
                    Worker::begin(TARGET, PRIOR, Mode::Background, |_| panic!("no loan")).is_err()
                );
            });
    }

    #[tokio::test]
    async fn host_and_tool_mode_propagate_to_native_workers_without_leaking() {
        let args = serde_json::json!({"delivery_mode":"foreground"});
        assert_eq!(
            Dispatch::current().for_tool("click", &args).mode,
            DesktopMode::Background
        );
        DesktopMode::Foreground
            .scope(async {
                let direct = Dispatch::current().for_tool("click", &args);
                assert_eq!(direct.mode, DesktopMode::Foreground);
                assert!(spawn_blocking(DesktopMode::foreground).await.unwrap());
                let isolated =
                    direct.for_tool("click", &serde_json::json!({"delivery_mode":"background"}));
                assert!(isolated.background_machine().is_some());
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

    #[test]
    fn foreground_cursor_is_scoped_to_a_live_opt_in() {
        use crate::agent_cursor::{forget_input_origin, overlay_suppressed, set_explicit_cursor};
        let key = "test.explicit.foreground.cursor";
        let args = serde_json::json!({"_session_id":key});
        let visible = || {
            Dispatch {
                mode: DesktopMode::Foreground,
                ..Default::default()
            }
            .for_tool("click", &args)
            .run(|| {
                use cua_driver_contract::Platform::{Linux, Macos, Windows};
                let visible = !overlay_suppressed(key);
                for platform in [Linux, Macos, Windows] {
                    let id = crate::call::Call::parse(&args).cursor_key(platform);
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
        let hub = BackgroundMachine::default();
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
    fn repaint_is_only_a_wake_and_unrelated_events_cannot_refresh_stale_proof() {
        let hub = BackgroundMachine::default();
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
        let hub = BackgroundMachine::default();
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
        let hub = BackgroundMachine::default();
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
        let hub = BackgroundMachine::default();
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
        let hub = BackgroundMachine::default();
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
        assert!(!hub.borrowed());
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
        let hub = BackgroundMachine::default();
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
        let hub = BackgroundMachine::default();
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
        let hub = BackgroundMachine::default();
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
    }

    #[tokio::test(start_paused = true)]
    async fn pending_release_is_not_a_drained_restore_error() {
        let hub = BackgroundMachine::default();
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
}

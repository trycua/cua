// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A request can retain one focus loan between native calls. A single
//! deadline worker owns restoration, including on cancellation and unwind.
//! No focus token comes from arguments, session labels or a preview frame.

use super::{desktop, DesktopState, Event, Window};
use crate::tool::DesktopLease;
use anyhow::{bail, ensure, Result};
use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

pub const MAX_BORROW_DURATION: Duration = Duration::from_secs(2);
pub const MAX_IDLE_GAP: Duration = Duration::from_millis(250);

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
    Draining,
    Restoring,
}

#[derive(Default)]
struct Owner {
    stopped: OnceLock<&'static str>,
    failure: OnceLock<String>,
}

type Restore = Box<dyn FnOnce() -> Result<()> + Send>;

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
    started: Instant,
    last_input: Instant,
    ticket: u64,
    restore: Option<Restore>,
}

impl Loan {
    fn deadline(&self) -> Option<Instant> {
        (self.mode == Mode::Borrowed)
            .then(|| (self.started + MAX_BORROW_DURATION).min(self.last_input + MAX_IDLE_GAP))
    }

    fn revoke(&mut self, why: &'static str) {
        self.owner.stopped.get_or_init(|| why);
        self.yield_focus();
    }

    fn yield_focus(&mut self) {
        if self.phase != Phase::Restoring {
            self.phase = Phase::Draining;
        }
    }

    fn expire(&mut self, now: Instant) {
        if self.deadline().is_some_and(|limit| now >= limit) {
            self.revoke("borrowed focus expired");
        }
    }

    pub(super) fn observe(&mut self, event: Event, epoch: u64) {
        if matches!(self.phase, Phase::Draining | Phase::Restoring) {
            return;
        }
        let target = self.target;
        let own = |w: Window| w.pid != 0 && w.pid == target.pid;
        let unchanged = self.ticket + 1 == epoch;
        match event {
            Event::Disconnected => self.revoke("desktop event stream disconnected"),
            Event::Modal(w) if own(w) => self.revoke("target opened a modal window"),
            Event::Menu(w, true) if own(w) => self.revoke("target opened a menu"),
            Event::Close(w) if w.id == target.id => self.revoke("target closed"),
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
                    self.revoke("focus moved away from the guarded window");
                } else if unchanged {
                    self.ticket = epoch;
                }
            }
            // A changed surface needs another native proof before input.
            Event::Configure(w) if w.id == target.id => {}
            Event::Open(w) if own(w) => {}
            _ if unchanged => self.ticket = epoch,
            _ => {}
        }
    }
}

tokio::task_local! {
    static CURRENT: DesktopWatch;
}

/// The SDK executor and native blocking workers carry this in memory. The
/// outer request alone owns cancellation. Cloning the watch cannot extend it.
#[derive(Clone, Default)]
pub struct DesktopWatch {
    owner: Option<Arc<Owner>>,
    call: Option<DesktopLease>,
}

impl DesktopWatch {
    pub fn current() -> Self {
        let mut context = CURRENT.try_with(Clone::clone).unwrap_or_default();
        if let Some(lease) = DesktopLease::current() {
            context.call = Some(lease);
        }
        context
    }

    pub fn scope<F: Future>(self, future: F) -> impl Future<Output = F::Output> {
        CURRENT.scope(self, future)
    }

    pub fn run<T>(&self, work: impl FnOnce() -> T) -> T {
        CURRENT.sync_scope(self.clone(), work)
    }

    pub(crate) async fn prepare(
        &self,
        target: Window,
        foreground: bool,
    ) -> Result<Option<DesktopLease>> {
        let Some(owner) = &self.owner else {
            return Ok(None);
        };
        let hub = desktop();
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
                if loan.phase == Phase::Holding
                    && loan.target == target
                    && foreground == (loan.mode != Mode::Background)
                {
                    ensure!(!loan.busy, "a native worker is still running");
                    return Ok(loan.call.clone());
                }
                // A target or mode handoff must release the preceding one first.
                loan.yield_focus();
                hub.changed.notify_all();
            }
            changed.await;
        }
    }

    pub fn interrupt(&self, why: &'static str) {
        if let Some(owner) = &self.owner {
            owner.stopped.get_or_init(|| why);
            desktop().release(owner);
        }
    }

    /// Check cancellation without extending the native input idle deadline.
    pub fn check(&self) -> Result<()> {
        if let Some(why) = self.owner.as_ref().and_then(|o| o.stopped.get()) {
            bail!("input interrupted: {why}");
        }
        Ok(())
    }

    /// Admission of a native send, immediately before handing it to the OS.
    /// A release of a key or button already down must bypass this veto.
    pub fn admit(&self) -> Result<()> {
        let Some(owner) = &self.owner else {
            return Ok(());
        };
        let hub = desktop();
        let mut state = hub.lock();
        let epoch = state.view.epoch;
        let now = Instant::now();
        if let Some(loan) = state.loan.as_mut().filter(|l| Arc::ptr_eq(owner, &l.owner)) {
            loan.expire(now);
            if loan.phase != Phase::Holding || !loan.busy {
                loan.revoke("no checked worker owns the desktop");
            } else if loan.ticket != epoch {
                loan.revoke("desktop changed after target validation");
            }
            if owner.stopped.get().is_none() {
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

/// Like spawn_blocking, retaining request identity and lane ownership.
pub fn spawn_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> tokio::task::JoinHandle<T> {
    let context = DesktopWatch::current();
    tokio::task::spawn_blocking(move || context.run(work))
}

struct Cancel(DesktopWatch);
impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.interrupt("request ended");
    }
}

/// Bind direct actions, run_steps, QuickJS and a live plan to the same
/// request. Nested tools and SDK operations never open a second owner.
pub async fn request<F: Future>(future: F) -> Result<F::Output> {
    if DesktopWatch::current().owner.is_some() {
        return Ok(future.await);
    }
    let owner = Arc::new(Owner::default());
    let context = DesktopWatch {
        owner: Some(owner.clone()),
        call: None,
    };
    let _cancel = Cancel(context.clone());
    let result = context.clone().scope(future).await;
    context.interrupt("request ended");
    if !desktop()
        .lock()
        .loan
        .as_ref()
        .is_some_and(|l| Arc::ptr_eq(&l.owner, &owner))
        && owner.failure.get().is_none()
    {
        return Ok(result);
    }
    let drained = async {
        loop {
            let changed = desktop().wake.notified();
            if !desktop()
                .lock()
                .loan
                .as_ref()
                .is_some_and(|l| Arc::ptr_eq(&l.owner, &owner))
            {
                break;
            }
            changed.await;
        }
    };
    // A wedged OS call cannot block the response forever. The loan still
    // holds the desktop lane, subject to its normal stale-worker refusal.
    tokio::time::timeout(Duration::from_secs(1), drained)
        .await
        .map_err(|_| {
            anyhow::anyhow!("input may have been sent; native focus cleanup still pending")
        })?;
    if let Some(error) = owner.failure.get() {
        bail!("input may have been sent, but restoring focus failed: {error}");
    }
    Ok(result)
}

/// Covers the actual worker, including any native drain or compensation.
/// Only an exact target proof can move Acquiring to Holding.
pub struct Worker {
    owner: Arc<Owner>,
    single: bool,
    pub first: bool,
}

impl Worker {
    pub fn begin(
        target: Window,
        prior: Window,
        mode: Mode,
        restore: impl FnOnce() -> Result<()> + Send + 'static,
    ) -> Result<Self> {
        let context = DesktopWatch::current();
        let single = context.owner.is_none();
        let owner = context.owner.unwrap_or_default();
        let hub = desktop();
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
                    && loan.phase == Phase::Holding
                    && loan.target == target
                    && (mode == Mode::Background) == (loan.mode == Mode::Background),
                "prior desktop action has not released focus"
            );
            loan.busy = true;
        } else {
            state.loan = Some(Loan {
                owner: owner.clone(),
                target,
                prior,
                mode,
                call: context.call,
                phase: Phase::Acquiring,
                started: now,
                last_input: now,
                ticket: epoch,
                busy: true,
                restore: Some(Box::new(restore)),
            });
            hub.changed.notify_all();
        }
        Ok(Self {
            owner,
            single,
            first,
        })
    }

    /// Validate without holding the desktop mutex over native calls. A
    /// concurrent notification can invalidate the read. Retry only then,
    /// with an absolute cap even under a continuous stream of changes.
    pub fn validate(&self, mut read: impl FnMut() -> Result<()>) -> Result<()> {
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
        loan.expire(Instant::now());
        if let Some(why) = self.owner.stopped.get() {
            bail!("input interrupted: {why}");
        }
        ensure!(epoch == current, "desktop changed during native validation");
        loan.phase = Phase::Holding;
        loan.ticket = epoch;
        Ok(())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let hub = desktop();
        let mut state = hub.lock();
        let loan = state.loan.as_mut().expect("drain before release");
        loan.busy = false;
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
                    .wait_timeout_while(state, Duration::from_secs(1), |s| {
                        s.loan
                            .as_ref()
                            .is_some_and(|l| Arc::ptr_eq(&self.owner, &l.owner))
                    })
                    .unwrap_or_else(|p| p.into_inner()),
            );
        }
    }
}

impl DesktopState {
    fn release(&self, owner: &Arc<Owner>) {
        if let Some(loan) = self
            .lock()
            .loan
            .as_mut()
            .filter(|l| Arc::ptr_eq(&l.owner, owner))
        {
            loan.yield_focus();
            self.changed.notify_all();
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
                loan.expire(Instant::now());
                if loan.phase == Phase::Draining && !loan.busy {
                    loan.phase = Phase::Restoring;
                    let restore = loan.restore.take().expect("one restore per loan");
                    drop(state);
                    // A native callback can itself wait on desktop events.
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(restore))
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("restore panicked")));
                    state = self.lock();
                    let finished = state.loan.take().unwrap();
                    if let Err(error) = result {
                        let _ = finished.owner.failure.set(error.to_string());
                        let _ = finished
                            .owner
                            .stopped
                            .set("prior focus could not be restored");
                    }
                    drop(finished);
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
    use std::sync::atomic::{AtomicBool, Ordering};

    const TARGET: Window = Window { id: 4, pid: 10 };
    const PRIOR: Window = Window { id: 5, pid: 11 };

    fn loan(start: Instant) -> Loan {
        Loan {
            owner: Arc::default(),
            target: TARGET,
            prior: PRIOR,
            mode: Mode::Borrowed,
            call: None,
            phase: Phase::Holding,
            busy: false,
            started: start,
            last_input: start,
            ticket: 0,
            restore: None,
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
    }

    #[test]
    fn loss_then_recovery_never_rearms_the_request() {
        for event in [
            Event::Focus(PRIOR),
            Event::Modal(TARGET),
            Event::Menu(TARGET, true),
            Event::Disconnected,
            Event::Close(TARGET),
        ] {
            let mut held = loan(Instant::now());
            held.observe(event, 1);
            held.observe(Event::Focus(TARGET), 2);
            assert!(held.owner.stopped.get().is_some(), "{event:?}");
            assert_eq!(held.phase, Phase::Draining);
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

    // Exercises the real process-wide lane and timer. Keep these scenarios
    // in one test so concurrent test workers cannot share a synthetic desktop.
    #[tokio::test]
    async fn timer_drop_and_native_drain_are_independent_of_the_caller() {
        use tokio::sync::oneshot;
        let (tx, rx) = oneshot::channel();
        request(async {
            let worker = Worker::begin(TARGET, PRIOR, Mode::Borrowed, move || {
                tx.send(Instant::now()).unwrap();
                Ok(())
            })
            .unwrap();
            worker.checked(desktop().snapshot().epoch).unwrap();
            let before = Instant::now();
            DesktopWatch::current().admit().unwrap();
            drop(worker);
            let restored = tokio::time::timeout(Duration::from_secs(1), rx)
                .await
                .unwrap()
                .unwrap();
            assert!(restored >= before + MAX_IDLE_GAP);
            assert!(DesktopWatch::current().admit().is_err());
        })
        .await
        .unwrap();

        let restored = Arc::new(AtomicBool::new(false));
        let flag = restored.clone();
        let (send, recv) = oneshot::channel();
        let caller = tokio::spawn(request(async move {
            let worker = Worker::begin(TARGET, PRIOR, Mode::Borrowed, move || {
                flag.store(true, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
            worker.checked(desktop().snapshot().epoch).unwrap();
            send.send((DesktopWatch::current(), worker)).ok().unwrap();
            std::future::pending::<()>().await
        }));
        let (ctx, worker) = recv.await.unwrap();
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        assert!(ctx.admit().is_err());
        assert!(!restored.load(Ordering::SeqCst));
        drop(worker);
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let changed = desktop().wake.notified();
                if restored.load(Ordering::SeqCst) {
                    break;
                }
                changed.await;
            }
        })
        .await
        .unwrap();

        let result = request(async {
            let worker =
                Worker::begin(TARGET, PRIOR, Mode::Active, || bail!("no matching event")).unwrap();
            worker.checked(desktop().snapshot().epoch).unwrap();
            desktop().publish(Event::Configure(TARGET));
            assert!(DesktopWatch::current().admit().is_err());
            desktop().publish(Event::Focus(TARGET));
            assert!(DesktopWatch::current().admit().is_err());
        })
        .await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("no matching event"));
    }
}

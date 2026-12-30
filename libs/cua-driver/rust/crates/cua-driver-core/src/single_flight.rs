// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Admission and deadlines for blocking platform calls that cannot be
//! cancelled once they start (COM, WinRT, ScreenCaptureKit and similar
//! provider calls).
//!
//! A caller that gives up on a timed-out worker cannot stop it. The worker
//! therefore keeps the [`SingleFlight`] gate until the blocking call actually
//! returns, so retries fail fast instead of stranding one more thread per
//! attempt. When a timed-out worker finally returns, an optional cooldown
//! keeps a hot retry loop from immediately re-entering the same unhealthy
//! provider. [`run_within`] is the worker itself, [`Claim`] settles which side
//! wins when the deadline fires as the call is about to start, and
//! [`SharedCall`] lets later callers join a call instead of being refused.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Where a [`SingleFlight`] gate is. Only [`SingleFlight::try_acquire`],
/// [`SingleFlightDeadline::expire`] and the permit's drop change it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gate {
    /// No worker holds the gate.
    Open,
    /// One worker holds the gate. `stalled` is when its caller gave up on it,
    /// not when it stopped: it still holds the gate until its call returns.
    /// `ticket` keeps a late caller from giving up on a newer worker.
    Busy {
        ticket: u64,
        target: u64,
        stalled: Option<Instant>,
    },
    /// A timed-out worker returned; new work is refused until `until`.
    Cooling { until: Instant },
}

/// Result of waiting for a healthy [`SingleFlight`] holder to leave the gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BusyWait {
    /// The gate opened, switched to a different worker ticket, or entered cooldown.
    Changed,
    /// The active worker's deadline expired and the gate is now stalled.
    Stalled,
    /// The wait deadline elapsed while the same healthy worker still held the gate.
    TimedOut,
}

/// What kept a [`SingleFlight`] gate from admitting a worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// A worker on `target` holds the gate. `stalled` is when its caller gave
    /// up on it.
    Busy {
        target: u64,
        stalled: Option<Instant>,
    },
    /// A timed-out worker returned a moment ago.
    Cooling,
}

/// Why a bounded worker has no result for its caller.
#[derive(Debug)]
pub enum Unanswered {
    /// The gate refused the worker, so it never started.
    Refused(Refusal),
    /// The worker thread could not be started.
    NotStarted(std::io::Error),
    /// The deadline passed. The worker still runs and keeps its gate.
    TimedOut,
    /// The worker ended without a result: it panicked.
    Lost,
}

/// Run `work` on its own thread and wait at most `timeout` for it. A worker
/// that times out keeps running; only [`SingleFlight::run`] bounds how many do.
pub fn run_within<T: Send + 'static>(
    thread_name: &str,
    timeout: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Unanswered> {
    let (sender, receiver) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || {
            let _ = sender.send(work());
        })
        .map_err(Unanswered::NotStarted)?;
    receiver.recv_timeout(timeout).map_err(|error| match error {
        mpsc::RecvTimeoutError::Timeout => Unanswered::TimedOut,
        mpsc::RecvTimeoutError::Disconnected => Unanswered::Lost,
    })
}

/// Which side owns a call that must not start once its caller gave up: the
/// worker [begins](Self::begin) it, or the caller [cancels](Self::cancel) it.
/// The first one wins and the other learns so.
#[derive(Clone, Debug, Default)]
pub struct Claim(Arc<AtomicU8>);

impl Claim {
    const PENDING: u8 = 0;
    const BEGUN: u8 = 1;
    const CANCELLED: u8 = 2;

    fn take(&self, to: u8) -> bool {
        self.0
            .compare_exchange(Self::PENDING, to, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Claim the call right before starting it. `false` once the caller
    /// cancelled it: the worker must then skip it.
    pub fn begin(&self) -> bool {
        self.take(Self::BEGUN)
    }

    /// Give the call up. `false` when it already began, so its effect is
    /// unknown until it returns.
    pub fn cancel(&self) -> bool {
        self.take(Self::CANCELLED)
    }
}

#[derive(Debug)]
pub struct SingleFlight {
    gate: Mutex<Gate>,
    /// Signalled when a worker returns or stalls.
    turn: Condvar,
    tickets: AtomicU64,
    cooldown: Duration,
}

impl SingleFlight {
    /// A gate that, after a timed-out worker returns, refuses new work for
    /// `cooldown`. Pass [`Duration::ZERO`] to reopen as soon as it returns.
    pub const fn new(cooldown: Duration) -> Self {
        Self {
            gate: Mutex::new(Gate::Open),
            turn: Condvar::new(),
            tickets: AtomicU64::new(0),
            cooldown,
        }
    }

    /// Admit one worker, or return `None` while another worker holds the gate
    /// or the recovery cooldown is running. Move the permit into the worker so
    /// the gate stays closed until the blocking call returns.
    pub fn try_acquire(self: &Arc<Self>) -> Option<SingleFlightPermit> {
        self.try_acquire_for(0).ok()
    }

    /// [`Self::try_acquire`] for work on `target`. A refusal names the target
    /// of the worker that holds the gate, if one does.
    pub fn try_acquire_for(self: &Arc<Self>, target: u64) -> Result<SingleFlightPermit, Refusal> {
        self.acquire(target, None)
    }

    /// Like [`Self::try_acquire_for`], reusing a caller-supplied cancellation
    /// flag so the caller can signal the worker synchronously before or after
    /// acquisition without marking the gate stalled, and returning the active
    /// worker's ticket on a healthy (non-stalled) `Busy` refusal so callers can
    /// wait for that specific flight via [`Self::wait_while_busy_until`].
    pub fn try_acquire_for_with_flag_or_ticket(
        self: &Arc<Self>,
        target: u64,
        timed_out: Arc<AtomicBool>,
    ) -> Result<SingleFlightPermit, (Refusal, Option<u64>)> {
        self.acquire_with_flag(target, None, Duration::ZERO, timed_out)
    }

    /// Wait until the gate is no longer held by a healthy (non-stalled) worker
    /// matching `expected_ticket` (or any healthy worker when `None`), or until
    /// `until` elapses.
    pub fn wait_while_busy_until(&self, expected_ticket: Option<u64>, until: Instant) -> BusyWait {
        let mut gate = self.lock();
        loop {
            match *gate {
                Gate::Busy {
                    ticket,
                    stalled: None,
                    ..
                } if expected_ticket.is_none_or(|expected| ticket == expected) => {}
                Gate::Busy {
                    stalled: Some(_), ..
                } => return BusyWait::Stalled,
                Gate::Open | Gate::Busy { .. } | Gate::Cooling { .. } => {
                    return BusyWait::Changed;
                }
            }
            let Some(remaining) = until.checked_duration_since(Instant::now()) else {
                return BusyWait::TimedOut;
            };
            let (guard, timeout) = self
                .turn
                .wait_timeout(gate, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            gate = guard;
            if timeout.timed_out() {
                return match *gate {
                    Gate::Busy {
                        ticket,
                        stalled: None,
                        ..
                    } if expected_ticket.is_none_or(|expected| ticket == expected) => {
                        BusyWait::TimedOut
                    }
                    Gate::Busy {
                        stalled: Some(_), ..
                    } => BusyWait::Stalled,
                    Gate::Open | Gate::Busy { .. } | Gate::Cooling { .. } => BusyWait::Changed,
                };
            }
        }
    }

    /// Admit a worker, behind the one that holds the gate if `until` allows.
    /// One that stalled is not waited for: nobody knows when it returns.
    fn acquire(
        self: &Arc<Self>,
        target: u64,
        until: Option<Instant>,
    ) -> Result<SingleFlightPermit, Refusal> {
        self.acquire_with_flag(target, until, Duration::ZERO, Arc::default())
            .map_err(|(refusal, _)| refusal)
    }

    /// Admit a worker, behind the one that holds the gate if `until` allows.
    /// A worker whose caller gave up is waited for only while it stalled less
    /// than `stall_patience` ago; [`Duration::ZERO`] never waits for one.
    fn acquire_with_flag(
        self: &Arc<Self>,
        target: u64,
        until: Option<Instant>,
        stall_patience: Duration,
        timed_out: Arc<AtomicBool>,
    ) -> Result<SingleFlightPermit, (Refusal, Option<u64>)> {
        let mut gate = self.lock();
        loop {
            match *gate {
                Gate::Busy {
                    ticket,
                    target,
                    stalled,
                } => {
                    let now = Instant::now();
                    let stall_left = match stalled {
                        None => Some(Duration::MAX),
                        Some(since) => stall_patience
                            .checked_sub(now.saturating_duration_since(since))
                            .filter(|left| !left.is_zero()),
                    };
                    let Some(left) = until
                        .zip(stall_left)
                        .and_then(|(until, patience)| {
                            until
                                .checked_duration_since(now)
                                .map(|left| left.min(patience))
                        })
                        .filter(|left| !left.is_zero())
                    else {
                        let busy_ticket = stalled.is_none().then_some(ticket);
                        return Err((Refusal::Busy { target, stalled }, busy_ticket));
                    };
                    let woken = self.turn.wait_timeout(gate, left);
                    gate = woken.unwrap_or_else(|poisoned| poisoned.into_inner()).0;
                }
                Gate::Cooling { until } if Instant::now() < until => {
                    return Err((Refusal::Cooling, None));
                }
                Gate::Open | Gate::Cooling { .. } => break,
            }
        }
        let ticket = self.tickets.fetch_add(1, Ordering::Relaxed);
        *gate = Gate::Busy {
            ticket,
            target,
            stalled: None,
        };
        Ok(SingleFlightPermit {
            gate: Arc::clone(self),
            ticket,
            timed_out,
        })
    }

    /// Run `work` on its own thread under this gate and wait at most `timeout`
    /// for it. `work` receives the flag that is set once the caller gives up,
    /// so it can skip side effects nobody will observe.
    pub fn run<T: Send + 'static>(
        self: &Arc<Self>,
        thread_name: &str,
        timeout: Duration,
        work: impl FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
    ) -> Result<T, Unanswered> {
        self.run_for(0, thread_name, timeout, work)
    }

    /// [`Self::run`] for work on `target`, which a refusal names.
    pub fn run_for<T: Send + 'static>(
        self: &Arc<Self>,
        target: u64,
        thread_name: &str,
        timeout: Duration,
        work: impl FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
    ) -> Result<T, Unanswered> {
        let permit = self.acquire(target, None).map_err(Unanswered::Refused)?;
        permit.run(thread_name, timeout, work)
    }

    /// [`Self::run`], behind the worker that holds the gate. The turn and the
    /// work both have to come before `deadline`.
    pub fn run_next<T: Send + 'static>(
        self: &Arc<Self>,
        thread_name: &str,
        deadline: Instant,
        work: impl FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
    ) -> Result<T, Unanswered> {
        let permit = self
            .acquire(0, Some(deadline))
            .map_err(Unanswered::Refused)?;
        let left = deadline.saturating_duration_since(Instant::now());
        permit.run(thread_name, left, work)
    }

    /// [`Self::run_next`], also waiting behind a worker whose caller already
    /// gave up, as long as that worker stalled less than `stall_patience` ago.
    ///
    /// For calls where a stalled worker usually means the provider is slow
    /// right now and will answer soon: the next caller queues for its turn
    /// instead of being refused at once. A worker stalled for longer than
    /// `stall_patience` is treated as wedged and refused immediately with
    /// [`Refusal::Busy`], so the caller can route around it.
    pub fn run_next_within_stall_patience<T: Send + 'static>(
        self: &Arc<Self>,
        thread_name: &str,
        deadline: Instant,
        stall_patience: Duration,
        work: impl FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
    ) -> Result<T, Unanswered> {
        let permit = self
            .acquire_with_flag(0, Some(deadline), stall_patience, Arc::default())
            .map_err(|(refusal, _)| Unanswered::Refused(refusal))?;
        let left = deadline.saturating_duration_since(Instant::now());
        permit.run(thread_name, left, work)
    }

    /// Whether a worker currently holds the gate.
    pub fn is_in_flight(&self) -> bool {
        matches!(*self.lock(), Gate::Busy { .. })
    }

    fn lock(&self) -> MutexGuard<'_, Gate> {
        self.gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The gate once a timed-out worker has returned.
    fn after_timeout(&self) -> Gate {
        if self.cooldown.is_zero() {
            Gate::Open
        } else {
            Gate::Cooling {
                until: Instant::now() + self.cooldown,
            }
        }
    }
}

/// Ownership of a [`SingleFlight`] gate. Dropping it reopens the gate, or
/// starts the cooldown if the caller's deadline expired first.
#[derive(Debug)]
pub struct SingleFlightPermit {
    gate: Arc<SingleFlight>,
    ticket: u64,
    timed_out: Arc<AtomicBool>,
}

impl SingleFlightPermit {
    /// The flag set when the caller's deadline expires. Workers that can stop
    /// early poll it as their cancellation signal.
    pub fn timeout_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.timed_out)
    }

    /// Whether the caller gave up on this worker.
    pub fn timed_out(&self) -> bool {
        self.timed_out.load(Ordering::Acquire)
    }

    /// Run `work` on its own thread and wait at most `timeout` for it.
    fn run<T: Send + 'static>(
        self,
        thread_name: &str,
        timeout: Duration,
        work: impl FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
    ) -> Result<T, Unanswered> {
        let deadline = self.deadline();
        let answer = run_within(thread_name, timeout, move || {
            // Dropped here even if `work` unwinds: the gate is open again
            // before the caller hears of the result.
            let permit = self;
            work(permit.timeout_flag())
        });
        if matches!(answer, Err(Unanswered::TimedOut)) {
            deadline.expire();
        }
        answer
    }

    /// The caller's handle for giving up on this worker. Take it before
    /// moving the permit into the worker.
    pub fn deadline(&self) -> SingleFlightDeadline {
        SingleFlightDeadline {
            gate: Arc::clone(&self.gate),
            ticket: self.ticket,
            timed_out: Arc::clone(&self.timed_out),
        }
    }
}

impl Drop for SingleFlightPermit {
    fn drop(&mut self) {
        let mut gate = self.gate.lock();
        *gate = if matches!(
            *gate,
            Gate::Busy {
                stalled: Some(_),
                ..
            }
        ) {
            self.gate.after_timeout()
        } else {
            Gate::Open
        };
        drop(gate);
        self.gate.turn.notify_all();
    }
}

/// The caller's side of a [`SingleFlightPermit`].
#[derive(Debug)]
pub struct SingleFlightDeadline {
    gate: Arc<SingleFlight>,
    ticket: u64,
    timed_out: Arc<AtomicBool>,
}

impl SingleFlightDeadline {
    /// The caller's deadline fired. Signal the worker, and mark the gate so
    /// the worker's return starts the cooldown. A worker that returned
    /// between the deadline and this call already reopened the gate, so the
    /// cooldown starts now instead, unless a newer worker holds the gate.
    pub fn expire(&self) {
        self.timed_out.store(true, Ordering::Release);
        let mut gate = self.gate.lock();
        let notify = match &mut *gate {
            Gate::Busy {
                ticket, stalled, ..
            } => {
                if *ticket == self.ticket && stalled.is_none() {
                    *stalled = Some(Instant::now());
                    true
                } else {
                    false
                }
            }
            Gate::Open | Gate::Cooling { .. } => {
                *gate = self.gate.after_timeout();
                true
            }
        };
        drop(gate);
        if notify {
            self.gate.turn.notify_all();
        }
    }
}

/// One blocking call at a time, shared: a caller that asks about the same
/// `key` while a call is in flight waits on that call instead of starting
/// another or being refused. A call that never returns therefore costs one
/// blocked thread, not one per caller. Nothing is kept once the call returned.
pub struct SharedCall<K, T> {
    pending: Mutex<Option<Arc<Pending<K, T>>>>,
}

struct Pending<K, T> {
    key: K,
    answer: Mutex<Option<T>>,
    done: Condvar,
}

impl<K, T> SharedCall<K, T>
where
    K: PartialEq + Send + Sync + 'static,
    T: Clone + Send + 'static,
{
    pub const fn new() -> Self {
        Self {
            pending: Mutex::new(None),
        }
    }

    /// The answer of the call in flight for `key`, or of a new one running
    /// `work`. `None` when it does not answer within `timeout` or could not be
    /// started. Neither says anything about what it asked.
    pub fn ask(
        &'static self,
        key: K,
        thread_name: &str,
        timeout: Duration,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let pending = self.join_or_start(key, thread_name, work)?;
        let answer = pending.answer.lock().ok()?;
        let (answer, _) = pending
            .done
            .wait_timeout_while(answer, timeout, |answer| answer.is_none())
            .ok()?;
        answer.clone()
    }

    fn join_or_start(
        &'static self,
        key: K,
        thread_name: &str,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Option<Arc<Pending<K, T>>> {
        let mut slot = self.pending.lock().ok()?;
        if let Some(pending) = slot.as_ref().filter(|pending| pending.key == key) {
            return Some(Arc::clone(pending));
        }
        let pending = Arc::new(Pending {
            key,
            answer: Mutex::new(None),
            done: Condvar::new(),
        });
        let worker = Arc::clone(&pending);
        std::thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || {
                // A panic must not leave the slot taken for good.
                let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).ok();
                // Publish and free the slot together, under the slot lock: a
                // caller sees either this call in flight or no call at all,
                // never a finished one it would reuse as a stale answer.
                let slot = self.pending.lock();
                if let Ok(mut done) = worker.answer.lock() {
                    *done = answer;
                }
                if let Ok(mut slot) = slot {
                    if slot
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &worker))
                    {
                        *slot = None;
                    }
                }
                worker.done.notify_all();
            })
            .ok()?;
        *slot = Some(Arc::clone(&pending));
        Some(pending)
    }
}

impl<K, T> Default for SharedCall<K, T>
where
    K: PartialEq + Send + Sync + 'static,
    T: Clone + Send + 'static,
{
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(gate: &SingleFlight) -> Gate {
        *gate.lock()
    }

    #[test]
    fn a_worker_that_returns_in_time_reopens_the_gate_at_once() {
        let gate = Arc::new(SingleFlight::new(Duration::from_secs(60)));
        assert_eq!(state(&gate), Gate::Open);

        let permit = gate.try_acquire().expect("open gate admits");
        assert!(matches!(state(&gate), Gate::Busy { stalled: None, .. }));
        assert!(gate.is_in_flight());
        assert!(gate.try_acquire().is_none(), "second worker must wait");

        drop(permit);
        assert_eq!(state(&gate), Gate::Open);
        assert!(!gate.is_in_flight());
        assert!(gate.try_acquire().is_some(), "reopened without cooldown");
    }

    #[test]
    fn a_timed_out_worker_keeps_the_gate_then_cools_down_then_reopens() {
        let gate = Arc::new(SingleFlight::new(Duration::from_millis(50)));
        let permit = gate.try_acquire().expect("open gate admits");
        let deadline = permit.deadline();

        deadline.expire();
        assert!(matches!(
            state(&gate),
            Gate::Busy {
                stalled: Some(_),
                ..
            }
        ));
        assert!(permit.timed_out());
        assert!(permit.timeout_flag().load(Ordering::Acquire));
        assert!(gate.is_in_flight(), "a timeout does not stop the worker");
        assert!(gate.try_acquire().is_none());

        drop(permit);
        assert!(matches!(state(&gate), Gate::Cooling { .. }));
        assert!(!gate.is_in_flight());
        assert!(gate.try_acquire().is_none(), "late return starts cooldown");

        std::thread::sleep(Duration::from_millis(80));
        let permit = gate.try_acquire().expect("gate recovers after cooldown");
        assert!(matches!(state(&gate), Gate::Busy { stalled: None, .. }));
        drop(permit);
        assert_eq!(state(&gate), Gate::Open);
    }

    #[test]
    fn run_next_within_stall_patience_waits_for_a_recent_stall_and_refuses_a_wedged_one() {
        use std::sync::mpsc;

        // A worker that stalled a moment ago: the next caller queues and runs
        // as soon as it returns, instead of being refused.
        let gate = Arc::new(SingleFlight::new(Duration::ZERO));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let stuck = gate.run_next(
            "stuck",
            Instant::now() + Duration::from_millis(50),
            move |_| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            },
        );
        assert!(matches!(stuck, Err(Unanswered::TimedOut)));
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(matches!(
            state(&gate),
            Gate::Busy {
                stalled: Some(_),
                ..
            }
        ));
        assert!(matches!(
            gate.run_next("plain", Instant::now() + Duration::from_secs(1), |_| 1),
            Err(Unanswered::Refused(Refusal::Busy {
                stalled: Some(_),
                ..
            }))
        ));
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            let _ = release_tx.send(());
        });
        let waited = gate.run_next_within_stall_patience(
            "patient",
            Instant::now() + Duration::from_secs(2),
            Duration::from_secs(5),
            |_| 7,
        );
        assert_eq!(waited.ok(), Some(7));
        releaser.join().unwrap();
        assert_eq!(state(&gate), Gate::Open);

        // A worker stalled for longer than the patience: refused at once.
        let gate = Arc::new(SingleFlight::new(Duration::ZERO));
        let permit = gate.try_acquire().expect("open gate admits");
        permit.deadline().expire();
        std::thread::sleep(Duration::from_millis(30));
        let started = Instant::now();
        assert!(matches!(
            gate.run_next_within_stall_patience(
                "patient",
                Instant::now() + Duration::from_secs(2),
                Duration::from_millis(10),
                |_| 7,
            ),
            Err(Unanswered::Refused(Refusal::Busy {
                stalled: Some(_),
                ..
            }))
        ));
        assert!(started.elapsed() < Duration::from_secs(1));

        // A recent stall that outlasts the caller's deadline: refused once the
        // deadline passes, never run late.
        let started = Instant::now();
        assert!(matches!(
            gate.run_next_within_stall_patience(
                "patient",
                Instant::now() + Duration::from_millis(40),
                Duration::from_secs(5),
                |_| 7,
            ),
            Err(Unanswered::Refused(Refusal::Busy { .. }))
        ));
        assert!(started.elapsed() >= Duration::from_millis(40));
        drop(permit);
    }

    #[test]
    fn run_next_within_stall_patience_wakes_when_patience_expires_before_deadline() {
        let gate = Arc::new(SingleFlight::new(Duration::ZERO));
        let permit = gate.try_acquire().expect("open gate admits");
        permit.deadline().expire();
        std::thread::sleep(Duration::from_millis(10));

        let started = Instant::now();
        let result = gate.run_next_within_stall_patience(
            "patient",
            started + Duration::from_secs(2),
            Duration::from_millis(50),
            |_| panic!("a refused worker must not start"),
        );
        let elapsed = started.elapsed();

        let since = match result {
            Err(Unanswered::Refused(Refusal::Busy {
                stalled: Some(since),
                ..
            })) => since,
            other => panic!("expected stalled Busy refusal, got {other:?}"),
        };
        assert!(since.elapsed() >= Duration::from_millis(50));
        assert!(
            elapsed < Duration::from_millis(500),
            "caller should wake when stall patience expires, not at deadline (waited {elapsed:?})"
        );
        drop(permit);
    }

    #[test]
    fn a_worker_that_returns_before_its_deadline_is_observed_still_cools_down() {
        let gate = Arc::new(SingleFlight::new(Duration::from_secs(60)));
        let permit = gate.try_acquire().unwrap();
        let deadline = permit.deadline();
        drop(permit);
        assert_eq!(state(&gate), Gate::Open);

        deadline.expire();
        assert!(matches!(state(&gate), Gate::Cooling { .. }));
        assert!(gate.try_acquire().is_none());
    }

    #[test]
    fn zero_cooldown_reopens_as_soon_as_the_timed_out_worker_returns() {
        let gate = Arc::new(SingleFlight::new(Duration::ZERO));
        let permit = gate.try_acquire().unwrap();
        permit.deadline().expire();
        assert!(matches!(
            state(&gate),
            Gate::Busy {
                stalled: Some(_),
                ..
            }
        ));
        assert!(gate.try_acquire().is_none());
        drop(permit);
        assert_eq!(state(&gate), Gate::Open);
        assert!(gate.try_acquire().is_some());
    }

    #[test]
    fn a_late_timeout_cannot_stall_a_newer_worker() {
        let gate = Arc::new(SingleFlight::new(Duration::from_secs(60)));
        let late = gate.try_acquire().expect("first worker").deadline();
        let current = gate.try_acquire().expect("the gate is open again");
        late.expire();
        assert!(matches!(state(&gate), Gate::Busy { stalled: None, .. }));
        drop(current);
        assert_eq!(state(&gate), Gate::Open);
    }

    #[test]
    fn a_refusal_names_the_target_and_says_whether_its_caller_gave_up() {
        let gate = Arc::new(SingleFlight::new(Duration::from_secs(60)));
        let permit = gate.try_acquire_for(7).unwrap();
        let refused = |gate: &Arc<SingleFlight>| gate.try_acquire_for(8).unwrap_err();
        assert_eq!(
            refused(&gate),
            Refusal::Busy {
                target: 7,
                stalled: None
            }
        );
        permit.deadline().expire();
        assert!(matches!(
            refused(&gate),
            Refusal::Busy {
                target: 7,
                stalled: Some(_)
            }
        ));
        drop(permit);
        assert_eq!(refused(&gate), Refusal::Cooling);
    }

    #[test]
    fn a_run_answers_and_a_panicking_worker_reopens_the_gate() {
        let gate = Arc::new(SingleFlight::new(Duration::from_secs(60)));
        let second = Duration::from_secs(5);
        assert_eq!(gate.run("test-run", second, |_| 7).unwrap(), 7);
        let lost = gate.run("test-panic", second, |_| -> u8 { panic!("worker died") });
        assert!(matches!(lost, Err(Unanswered::Lost)));
        assert_eq!(gate.run("test-run", second, |_| 8).unwrap(), 8);
    }

    #[test]
    fn a_blocked_run_returns_at_its_deadline_and_holds_one_thread() {
        let gate = Arc::new(SingleFlight::new(Duration::ZERO));
        let (release, blocked) = mpsc::channel::<()>();
        let (gave_up, observed) = mpsc::channel();
        let first = gate.run(
            "test-blocked",
            Duration::from_millis(20),
            move |timed_out| {
                let _ = blocked.recv();
                gave_up.send(timed_out.load(Ordering::Acquire)).unwrap();
            },
        );
        assert!(matches!(first, Err(Unanswered::TimedOut)));
        let second = gate.run("test-refused", Duration::from_secs(5), |_| {
            panic!("a refused worker must not start")
        });
        assert!(matches!(
            second,
            Err(Unanswered::Refused(Refusal::Busy {
                stalled: Some(_),
                ..
            }))
        ));
        release.send(()).unwrap();
        assert!(observed.recv_timeout(Duration::from_secs(5)).unwrap());
        let end = Instant::now() + Duration::from_secs(5);
        while gate.is_in_flight() && Instant::now() < end {
            std::thread::yield_now();
        }
        assert_eq!(
            gate.run("test-again", Duration::from_secs(5), |_| 3)
                .unwrap(),
            3
        );
    }

    #[test]
    fn the_next_run_waits_for_a_working_worker_but_not_for_a_stalled_one() {
        let gate = Arc::new(SingleFlight::new(Duration::ZERO));
        let soon = || Instant::now() + Duration::from_secs(5);
        let held = gate.try_acquire().unwrap();
        let next = gate.clone();
        let next = std::thread::spawn(move || next.run_next("test-next", soon(), |_| 5));
        drop(held);
        assert_eq!(next.join().unwrap().unwrap(), 5);

        let refused = |deadline| {
            let answer = gate.run_next("test-refused", deadline, |_| {
                panic!("a refused worker must not start")
            });
            match answer {
                Err(Unanswered::Refused(Refusal::Busy { stalled, .. })) => stalled.is_some(),
                other => panic!("{other:?}"),
            }
        };
        let held = gate.try_acquire().unwrap();
        assert!(!refused(Instant::now() + Duration::from_millis(5)));
        let stall = held.deadline();
        let waiting = gate.clone();
        let waiting = std::thread::spawn(move || {
            let answer = waiting.run_next("test-stalled", soon(), |_| ());
            matches!(answer, Err(Unanswered::Refused(_)))
        });
        stall.expire();
        assert!(waiting.join().unwrap());
        assert!(refused(soon()));
    }

    #[test]
    fn a_claim_goes_to_whichever_side_took_it_first() {
        let begun = Claim::default();
        assert!(begun.begin());
        assert!(!begun.cancel(), "a call that began cannot be cancelled");
        let cancelled = Claim::default();
        assert!(cancelled.cancel());
        assert!(
            !cancelled.clone().begin(),
            "a cancelled call must not start"
        );
    }

    #[test]
    fn callers_share_the_call_in_flight_and_never_a_finished_one() {
        static CALL: SharedCall<&str, u8> = SharedCall::new();
        let (release, blocked) = mpsc::channel::<()>();
        let short = Duration::from_millis(20);
        let long = Duration::from_secs(5);
        assert_eq!(
            CALL.ask("file", "test-shared", short, move || {
                let _ = blocked.recv();
                1
            }),
            None
        );
        // The same question waits on the same blocked call. Another one runs.
        assert_eq!(CALL.ask("file", "test-shared", short, || 2), None);
        assert_eq!(CALL.ask("other", "test-shared", long, || 3), Some(3));
        release.send(()).unwrap();
        assert_eq!(CALL.ask("other", "test-shared", long, || 4), Some(4));
        assert_eq!(CALL.ask("file", "test-shared", long, || 5), Some(5));
    }

    #[test]
    fn a_panicking_shared_call_frees_the_slot() {
        static CALL: SharedCall<(), u8> = SharedCall::new();
        let lost = CALL.ask((), "test-shared", Duration::from_millis(50), || {
            panic!("died")
        });
        assert_eq!(lost, None);
        assert_eq!(
            CALL.ask((), "test-shared", Duration::from_secs(5), || 1),
            Some(1)
        );
    }

    #[test]
    fn repeated_expire_preserves_initial_stalled_timestamp() {
        let gate = Arc::new(SingleFlight::new(Duration::ZERO));
        let permit = gate.try_acquire_for(7).expect("open gate admits");
        let deadline = permit.deadline();
        deadline.expire();
        let first = match gate.try_acquire_for(8).unwrap_err() {
            Refusal::Busy {
                stalled: Some(since),
                ..
            } => since,
            other => panic!("expected stalled refusal, got {other:?}"),
        };
        while Instant::now() <= first {
            std::hint::spin_loop();
        }
        deadline.expire();
        let second = match gate.try_acquire_for(8).unwrap_err() {
            Refusal::Busy {
                stalled: Some(since),
                ..
            } => since,
            other => panic!("expected stalled refusal, got {other:?}"),
        };
        assert_eq!(second, first);
        drop(permit);
        assert_eq!(state(&gate), Gate::Open);
    }

    #[test]
    fn wait_while_busy_wakes_on_release_ticket_change_stall_and_timeout() {
        let gate = Arc::new(SingleFlight::new(Duration::ZERO));
        let permit = gate.try_acquire_for(1).expect("first acquires");
        let (refusal, ticket) = gate
            .try_acquire_for_with_flag_or_ticket(2, Arc::new(AtomicBool::new(false)))
            .expect_err("second refused");
        assert_eq!(
            refusal,
            Refusal::Busy {
                target: 1,
                stalled: None
            }
        );
        let ticket = ticket.expect("healthy busy returns ticket");

        // Timeout when the same healthy holder remains past `until`.
        assert_eq!(
            gate.wait_while_busy_until(Some(ticket), Instant::now() + Duration::from_millis(10)),
            BusyWait::TimedOut
        );

        // Stale ticket returns Changed immediately even while another healthy holder is active.
        assert_eq!(
            gate.wait_while_busy_until(
                Some(ticket.wrapping_add(1)),
                Instant::now() + Duration::from_secs(5),
            ),
            BusyWait::Changed
        );

        // Dropping the permit wakes a waiter with Changed.
        let gate_rel = Arc::clone(&gate);
        let (started_tx, started_rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            gate_rel.wait_while_busy_until(Some(ticket), Instant::now() + Duration::from_secs(5))
        });
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(permit);
        assert_eq!(waiter.join().unwrap(), BusyWait::Changed);

        // Expiring the active deadline wakes a waiter immediately with Stalled.
        let permit2 = gate.try_acquire_for(3).expect("reacquires");
        let deadline2 = permit2.deadline();
        let (_, ticket2) = gate
            .try_acquire_for_with_flag_or_ticket(4, Arc::new(AtomicBool::new(false)))
            .expect_err("busy");
        let gate_stall = Arc::clone(&gate);
        let (started2_tx, started2_rx) = mpsc::channel();
        let waiter2 = std::thread::spawn(move || {
            started2_tx.send(()).unwrap();
            gate_stall.wait_while_busy_until(ticket2, Instant::now() + Duration::from_secs(5))
        });
        started2_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        deadline2.expire();
        assert_eq!(waiter2.join().unwrap(), BusyWait::Stalled);
        drop(permit2);
    }
}

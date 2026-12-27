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
    tickets: AtomicU64,
    cooldown: Duration,
}

impl SingleFlight {
    /// A gate that, after a timed-out worker returns, refuses new work for
    /// `cooldown`. Pass [`Duration::ZERO`] to reopen as soon as it returns.
    pub const fn new(cooldown: Duration) -> Self {
        Self {
            gate: Mutex::new(Gate::Open),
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
        self.try_acquire_for_with_flag(target, Arc::new(AtomicBool::new(false)))
    }

    /// Like [`Self::try_acquire_for`], reusing a caller-supplied cancellation
    /// flag so the caller can signal the worker synchronously before or after
    /// acquisition without marking the gate stalled.
    pub fn try_acquire_for_with_flag(
        self: &Arc<Self>,
        target: u64,
        timed_out: Arc<AtomicBool>,
    ) -> Result<SingleFlightPermit, Refusal> {
        let mut gate = self.lock();
        match *gate {
            Gate::Busy {
                target, stalled, ..
            } => return Err(Refusal::Busy { target, stalled }),
            Gate::Cooling { until } if Instant::now() < until => return Err(Refusal::Cooling),
            Gate::Open | Gate::Cooling { .. } => {}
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

    /// Start `work` on its own thread under this gate and send its outcome
    /// (`Some(value)` on return, `None` if `work` unwinds) through `sender`
    /// after the gate permit is released.
    ///
    /// Unlike [`Self::run`], the caller controls the receiving channel and can
    /// keep waiting past a hedge point or multiplex multiple flights on one
    /// channel. Call [`SingleFlightFlight::complete`] once a message from this
    /// flight is observed; dropping the handle beforehand expires its deadline.
    pub fn spawn<T, E>(
        self: &Arc<Self>,
        thread_name: &str,
        sender: mpsc::Sender<E>,
        wrap: impl FnOnce(Option<T>) -> E + Send + 'static,
        work: impl FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
    ) -> Result<SingleFlightFlight, Unanswered>
    where
        T: Send + 'static,
        E: Send + 'static,
    {
        self.spawn_for(0, thread_name, sender, wrap, work)
    }

    /// [`Self::spawn`] for work on `target`, which a refusal names.
    pub fn spawn_for<T, E>(
        self: &Arc<Self>,
        target: u64,
        thread_name: &str,
        sender: mpsc::Sender<E>,
        wrap: impl FnOnce(Option<T>) -> E + Send + 'static,
        work: impl FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
    ) -> Result<SingleFlightFlight, Unanswered>
    where
        T: Send + 'static,
        E: Send + 'static,
    {
        let permit = self.try_acquire_for(target).map_err(Unanswered::Refused)?;
        let deadline = permit.deadline();
        // A thread that does not start drops the closure and the permit with
        // it, reopening the gate without expiring the deadline.
        std::thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || {
                // Reverse declaration order ensures `permit` drops (releasing
                // the gate) before `notify` sends `wrap(None)` when `work`
                // unwinds.
                let mut notify = NotifyOnDrop {
                    sender,
                    wrap: Some(wrap),
                    value: None,
                };
                let permit = permit;
                let result = work(permit.timeout_flag());
                drop(permit);
                notify.value = Some(result);
            })
            .map_err(Unanswered::NotStarted)?;
        Ok(SingleFlightFlight {
            deadline: Some(deadline),
        })
    }

    /// [`Self::run`] for work on `target`, which a refusal names.
    pub fn run_for<T: Send + 'static>(
        self: &Arc<Self>,
        target: u64,
        thread_name: &str,
        timeout: Duration,
        work: impl FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
    ) -> Result<T, Unanswered> {
        let (sender, receiver) = mpsc::channel();
        let mut flight = self.spawn_for(target, thread_name, sender, |value| value, work)?;
        match receiver.recv_timeout(timeout) {
            Ok(Some(value)) => {
                flight.complete();
                Ok(value)
            }
            Ok(None) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                flight.complete();
                Err(Unanswered::Lost)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                drop(flight);
                Err(Unanswered::TimedOut)
            }
        }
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
        match &mut *gate {
            Gate::Busy {
                ticket, stalled, ..
            } => {
                if *ticket == self.ticket {
                    stalled.get_or_insert_with(Instant::now);
                }
            }
            Gate::Open | Gate::Cooling { .. } => *gate = self.gate.after_timeout(),
        }
    }
}

struct NotifyOnDrop<T, E, W: FnOnce(Option<T>) -> E> {
    sender: mpsc::Sender<E>,
    wrap: Option<W>,
    value: Option<T>,
}

impl<T, E, W: FnOnce(Option<T>) -> E> Drop for NotifyOnDrop<T, E, W> {
    fn drop(&mut self) {
        if let Some(wrap) = self.wrap.take() {
            let _ = self.sender.send(wrap(self.value.take()));
        }
    }
}

/// Caller handle for a worker launched via [`SingleFlight::spawn`] or
/// [`SingleFlight::spawn_for`].
///
/// Dropping the handle without calling [`Self::complete`] expires its
/// [`SingleFlightDeadline`], setting the worker's timeout flag and marking the
/// gate stalled until the worker releases its permit.
#[derive(Debug)]
pub struct SingleFlightFlight {
    deadline: Option<SingleFlightDeadline>,
}

impl SingleFlightFlight {
    /// Record that the worker's completion was observed so dropping this
    /// handle does not mark the gate stalled or start a cooldown.
    pub fn complete(&mut self) {
        self.deadline = None;
    }

    /// Signal the worker's timeout flag and mark the gate stalled if the
    /// worker has not yet returned.
    pub fn expire(mut self) {
        if let Some(deadline) = self.deadline.take() {
            deadline.expire();
        }
    }
}

impl Drop for SingleFlightFlight {
    fn drop(&mut self) {
        if let Some(deadline) = self.deadline.take() {
            deadline.expire();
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
    fn spawned_flight_notifies_on_return_and_panic_and_expires_on_drop() {
        let gate = Arc::new(SingleFlight::new(Duration::from_secs(60)));
        let (tx, rx) = mpsc::channel::<(&str, Option<u8>)>();

        let mut flight = gate
            .spawn("test-spawn-ok", tx.clone(), |v| ("ok", v), |_| 9)
            .expect("spawn succeeds");
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            ("ok", Some(9))
        );
        // Gate is already open before notification arrives.
        assert_eq!(state(&gate), Gate::Open);
        flight.complete();
        drop(flight);
        assert_eq!(state(&gate), Gate::Open);

        // Even with another sender clone alive, a panicking worker sends None
        // after releasing the gate.
        let mut panic_flight = gate
            .spawn(
                "test-spawn-panic",
                tx.clone(),
                |v| ("panic", v),
                |_| -> u8 { panic!("worker died") },
            )
            .expect("spawn after complete");
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            ("panic", None)
        );
        assert_eq!(state(&gate), Gate::Open);
        panic_flight.complete();
        drop(panic_flight);
        assert_eq!(state(&gate), Gate::Open);

        // Dropping a flight before completion marks the gate stalled and sets
        // the worker's timeout flag while holding the gate until it exits.
        let zero_gate = Arc::new(SingleFlight::new(Duration::ZERO));
        let (release, blocked) = mpsc::channel::<()>();
        let (flag_tx, flag_rx) = mpsc::channel::<bool>();
        let slow_flight = zero_gate
            .spawn(
                "test-spawn-slow",
                tx,
                |v| ("slow", v),
                move |timed_out| {
                    let _ = blocked.recv();
                    let _ = flag_tx.send(timed_out.load(Ordering::Acquire));
                    4
                },
            )
            .expect("spawn slow");
        assert!(zero_gate.is_in_flight());
        drop(slow_flight);
        drop(rx);
        assert!(matches!(
            zero_gate.try_acquire_for(1),
            Err(Refusal::Busy {
                stalled: Some(_),
                ..
            })
        ));
        release.send(()).unwrap();
        assert!(flag_rx.recv_timeout(Duration::from_secs(5)).unwrap());
        let end = Instant::now() + Duration::from_secs(5);
        while zero_gate.is_in_flight() && Instant::now() < end {
            std::thread::yield_now();
        }
        assert_eq!(state(&zero_gate), Gate::Open);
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
    fn try_acquire_for_with_flag_shares_cancel_flag_without_marking_stalled() {
        let gate = Arc::new(SingleFlight::new(Duration::ZERO));
        let flag = Arc::new(AtomicBool::new(false));
        let permit = gate
            .try_acquire_for_with_flag(7, Arc::clone(&flag))
            .expect("open gate admits");
        flag.store(true, Ordering::Release);
        assert!(permit.timed_out());
        assert!(matches!(
            state(&gate),
            Gate::Busy {
                target: 7,
                stalled: None,
                ..
            }
        ));
        drop(permit);
        assert_eq!(state(&gate), Gate::Open);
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
}

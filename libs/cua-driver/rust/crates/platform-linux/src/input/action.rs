// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The tool call a blocking input worker serves.
//!
//! A tool call stops waiting for its blocking worker at its deadline, but
//! the worker cannot be cancelled: it keeps running on the blocking pool.
//! Two mechanisms limit what it does afterwards.
//!
//! Every send takes the worker's `Request` explicitly. An abandoned call
//! can release held buttons and keys but cannot queue another press. A
//! child process already handed a command may run until it exits.
//!
//! Successor isolation: the action keeps the call's desktop lease until its
//! last holder drops, so whatever still goes out, cleanup or such a child,
//! ends before the next desktop action starts.

use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use anyhow::Result;
use cua_driver_core::desktop_state::{Dispatch, DragHold};

/// One tool call: its deadline, whether its caller stopped waiting, and
/// the desktop lease of the task that started it.
pub struct Action {
    deadline: Instant,
    phase: Mutex<Phase>,
    /// Held across each admitted send, so [`Action::abandon`] can wait for
    /// one under way after shutting the fenced sockets under `phase`.
    sending: Mutex<()>,
    watch: Dispatch,
}

#[derive(Default)]
struct Phase {
    /// The caller stopped waiting.
    abandoned: bool,
    /// A press is down whose release needs the fenced sockets, so abandoning
    /// leaves shutting them to [`Action::end_hold`].
    holding: bool,
    fenced: Vec<OwnedFd>,
}

impl Phase {
    /// Hold the fenced sockets for a new press, unless the caller stopped
    /// waiting. A refusal leaves alone the hold of an earlier press, whose
    /// release the server may not have read.
    fn hold(&mut self) -> bool {
        self.holding |= !self.abandoned;
        !self.abandoned
    }

    fn shut_abandoned(&mut self) {
        if self.abandoned && !self.holding {
            self.fenced.drain(..).for_each(|socket| shut_down(&socket));
        }
    }
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Action {
    pub fn new(budget: Duration) -> Arc<Self> {
        Arc::new(Self {
            deadline: Instant::now() + budget,
            phase: Mutex::default(),
            sending: Mutex::new(()),
            watch: Dispatch::current(),
        })
    }

    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Run `send`, which hands input events to the compositor, unless the
    /// call is past its deadline or abandoned. [`Action::abandon`] waits for
    /// a `send` under way, so nothing goes out once it has returned. `send`
    /// must not block: queue the events and flush them, then wait for the
    /// compositor outside.
    pub fn admit<T>(&self, send: impl FnOnce() -> T) -> Result<T> {
        self.queue(|| {
            self.watch.admit()?;
            Ok(send())
        })?
    }

    /// [`Action::admit`] a press whose release must follow on the same
    /// socket: abandoning still refuses every later send, but the fenced
    /// sockets stay open until [`Action::end_hold`]. `send` must flush, since
    /// what it leaves queued could go out after the caller stopped waiting.
    pub(super) fn admit_hold<T>(&self, send: impl FnOnce() -> T) -> Result<T> {
        self.admit(|| {
            let held = lock(&self.phase).hold();
            held.then(send)
        })?
        .ok_or_else(out_of_time)
    }

    /// Whether a press is held, with the fenced sockets open for its release.
    pub(super) fn is_holding(&self) -> bool {
        lock(&self.phase).holding
    }

    /// The releases are out: shut the fenced sockets if the caller left.
    pub(super) fn end_hold(&self) {
        let mut phase = lock(&self.phase);
        phase.holding = false;
        phase.shut_abandoned();
    }

    fn queue<T>(&self, send: impl FnOnce() -> T) -> Result<T> {
        let _sending = lock(&self.sending);
        if self.is_abandoned() || Instant::now() >= self.deadline {
            return Err(out_of_time());
        }
        self.watch.check()?;
        Ok(send())
    }

    /// The caller stopped waiting: refuse every later [`Action::admit`].
    pub fn abandon(&self) {
        let mut phase = lock(&self.phase);
        phase.abandoned = true;
        phase.shut_abandoned();
        let mut holding = phase.holding;
        drop(phase);
        // A press under way finishes its write, unless the server has stopped
        // reading: that write could block for good, so its socket is shut.
        while holding && matches!(self.sending.try_lock(), Err(TryLockError::WouldBlock)) {
            let mut phase = lock(&self.phase);
            if !phase.fenced.iter().all(is_writable) {
                phase.holding = false;
                phase.shut_abandoned();
            }
            holding = phase.holding;
            drop(phase);
            std::thread::sleep(Duration::from_micros(100));
        }
        drop(lock(&self.sending));
    }

    /// Whether the caller stopped waiting, so fenced sockets are shut unless
    /// a press is held.
    pub fn is_abandoned(&self) -> bool {
        lock(&self.phase).abandoned
    }

    /// Shut `socket` down once this action is abandoned, before waiting for a
    /// send under way, so nothing queued on it is written later.
    pub fn fence(&self, socket: impl AsFd) -> std::io::Result<()> {
        let socket = socket.as_fd().try_clone_to_owned()?;
        let mut phase = lock(&self.phase);
        phase.fenced.push(socket);
        phase.shut_abandoned();
        Ok(())
    }

    /// Abandon this action when the returned guard drops. Hold it where the
    /// caller waits, so a caller that is itself dropped (a cancelled future)
    /// abandons the action as one that timed out does.
    pub fn abandon_on_drop(self: &Arc<Self>) -> AbandonOnDrop {
        AbandonOnDrop(self.clone())
    }
}

pub(super) fn out_of_time() -> anyhow::Error {
    anyhow::anyhow!(
        "{}: the call ran out of time, so no further input was sent",
        super::foreground::CODE_TIMEOUT
    )
}

fn is_writable(socket: &OwnedFd) -> bool {
    let mut poll = libc::pollfd {
        fd: socket.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    unsafe { libc::poll(&mut poll, 1, 0) != 0 }
}

fn shut_down(socket: &OwnedFd) {
    unsafe { libc::shutdown(socket.as_raw_fd(), libc::SHUT_RDWR) };
}

/// Abandons its [`Action`] when dropped; see [`Action::abandon_on_drop`].
pub struct AbandonOnDrop(Arc<Action>);

impl Drop for AbandonOnDrop {
    fn drop(&mut self) {
        self.0.abandon();
    }
}

/// Input borrowed for one synchronous operation. Standalone callers have
/// no blocking worker. They still honor the core dispatch's stop and focus
/// checks. Only a worker or an outstanding release owns an action.
#[derive(Clone, Copy, Default)]
pub struct Request<'a> {
    pub(crate) action: Option<&'a Arc<Action>>,
    pub(crate) target: Option<cua_driver_core::desktop_state::Window>,
    pub(crate) gate: Option<&'a dyn crate::wayland::gate::InputGate>,
    pub(crate) transaction: Option<&'a cua_driver_core::lanes::DesktopLease>,
}

impl<'a> Request<'a> {
    pub(crate) fn new(action: &'a Arc<Action>) -> Self {
        Self {
            action: Some(action),
            ..Self::default()
        }
    }

    pub(crate) fn admit<T>(self, send: impl FnOnce() -> T) -> Result<T> {
        if let Some(action) = self.action {
            return action.admit(send);
        }
        Dispatch::current().admit()?;
        Ok(send())
    }

    pub(crate) fn send<T, E: Into<anyhow::Error>>(
        self,
        send: impl FnOnce() -> Result<T, E>,
    ) -> Result<T> {
        self.admit(send)?.map_err(Into::into)
    }

    /// Send and flush a press; see [`Action::admit_hold`].
    pub(super) fn send_hold<T, E: Into<anyhow::Error>>(
        self,
        send: impl FnOnce() -> Result<T, E>,
    ) -> Result<T> {
        match self.action {
            Some(action) => action.admit_hold(send)?.map_err(Into::into),
            None => self.send(send),
        }
    }

    /// A drag is about to press its button; see [`Dispatch::drag`].
    pub(super) fn drag(self, length: Duration) -> DragHold {
        match self.action {
            Some(action) => action.watch.drag(length),
            None => Dispatch::current().drag(length),
        }
    }

    /// Activation precedes target confirmation but is still cancellable.
    pub(super) fn activate<T>(self, send: impl FnOnce() -> T) -> Result<T> {
        if let Some(action) = self.action {
            return action.queue(send);
        }
        Dispatch::current().check()?;
        Ok(send())
    }

    pub(crate) fn fence(self, socket: impl AsFd) -> std::io::Result<()> {
        self.action.map_or(Ok(()), |action| action.fence(socket))
    }

    pub(crate) fn deadline(self, cap: Duration) -> Instant {
        let end = cua_driver_core::desktop_state::foreground::operation_deadline(cap);
        self.action.map_or(end, |action| end.min(action.deadline))
    }

    pub(crate) fn pause(self, cap: Duration) {
        std::thread::sleep(self.deadline(cap).saturating_duration_since(Instant::now()));
    }

    pub(super) fn abandoned(self) -> Option<Arc<Action>> {
        self.action.filter(|action| action.is_abandoned()).cloned()
    }
}

/// Abandon outstanding sends when the caller times out or drops the future.
/// A nested worker borrows its parent's remaining time and desktop lease.
pub async fn spawn_blocking_bounded<T: Send + 'static>(
    label: &'static str,
    budget: Duration,
    f: impl FnOnce(Request<'_>) -> Result<T> + Send + 'static,
) -> std::result::Result<Result<T>, tokio::task::JoinError> {
    let action = Action::new(budget);
    let _abandon = action.abandon_on_drop();
    action.run_bounded(label, budget, f).await
}

impl Action {
    pub(crate) async fn run_bounded<T: Send + 'static>(
        self: &Arc<Self>,
        label: &'static str,
        budget: Duration,
        f: impl FnOnce(Request<'_>) -> Result<T> + Send + 'static,
    ) -> std::result::Result<Result<T>, tokio::task::JoinError> {
        let budget = budget.min(self.deadline.saturating_duration_since(Instant::now()));
        let action = self.clone();
        let worker = move || action.watch.run(|| f(Request::new(&action)));
        match tokio::time::timeout(budget, tokio::task::spawn_blocking(worker)).await {
            Ok(joined) => joined,
            Err(_elapsed) => {
                self.abandon();
                Ok(Err(anyhow::anyhow!(
                    "{}: {label} did not complete within {budget:?}; the X server or the target \
                 application may be wedged. Take a screenshot before retrying",
                    super::foreground::CODE_TIMEOUT
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn x11_workers_keep_the_observer_and_step_role() {
        use cua_driver_core::pacing::{scope, StepPacing, BATCH_REPORT_WINDOW};
        use cua_driver_core::window_observation::with_observer;
        let worker = || async {
            spawn_blocking_bounded("observe", Duration::from_secs(3), |_| {
                let timeout = Duration::from_millis(800);
                Ok(Dispatch::current().report_budget(timeout, timeout))
            })
            .await
            .unwrap()
            .unwrap()
        };
        let watched = with_observer(scope(StepPacing::Single, worker())).await;
        assert_eq!(watched, BATCH_REPORT_WINDOW);
        assert_eq!(scope(StepPacing::Batched, worker()).await, watched);
        assert_eq!(worker().await, Duration::from_millis(800));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_timed_out_call_holds_the_desktop_until_its_late_cleanup_is_done() {
        use cua_driver_core::lanes::DesktopCall;
        // niri: call 1 focused its window, then waited in niri past its budget.
        // Its worker gives focus back afterwards. Desktop typing that started in
        // between would have focus moved away under it.
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let call_1 = {
            let events = events.clone();
            DesktopCall::acquire()
                .await
                .unwrap()
                .scope(spawn_blocking_bounded(
                    "call 1",
                    Duration::from_millis(50),
                    move |req| {
                        std::thread::sleep(Duration::from_millis(300));
                        // The next key is refused, but focus still goes back.
                        assert!(req.admit(|| ()).is_err());
                        events.lock().unwrap().push("call 1 gave focus back");
                        Ok(())
                    },
                ))
                .await
                .unwrap()
        };
        assert!(call_1.is_err());
        DesktopCall::acquire()
            .await
            .unwrap()
            .scope(async { events.lock().unwrap().push("call 2 typed") })
            .await;
        assert_eq!(
            *events.lock().unwrap(),
            ["call 1 gave focus back", "call 2 typed"]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn input_that_cannot_be_cancelled_never_overlaps_the_next_desktop_action() {
        use cua_driver_core::lanes::DesktopCall;
        // A wtype child does not read the call's action, and an abandoned XTest
        // call still sends its releases: a worker whose call timed out, or whose
        // caller went away, can still send input. That input must not reach
        // whatever the next desktop action targets.
        for budget in [50, 60_000] {
            let events = Arc::new(std::sync::Mutex::new(Vec::new()));
            let worker_events = events.clone();
            let call = DesktopCall::acquire().await.unwrap();
            let call_1 = async move {
                call.scope(spawn_blocking_bounded(
                    "call 1",
                    Duration::from_millis(budget),
                    move |_| {
                        std::thread::sleep(Duration::from_millis(300));
                        worker_events.lock().unwrap().push("call 1 typed");
                        Ok(())
                    },
                ))
                .await
            };
            // A 50 ms budget times out; with 60 s the caller is dropped first.
            let _ = tokio::time::timeout(Duration::from_millis(100), call_1).await;
            DesktopCall::acquire()
                .await
                .unwrap()
                .scope(async { events.lock().unwrap().push("call 2 typed") })
                .await;
            assert_eq!(
                *events.lock().unwrap(),
                ["call 1 typed", "call 2 typed"],
                "budget {budget} ms"
            );
        }
    }

    #[test]
    fn an_abandoned_or_expired_action_admits_nothing() {
        let action = Action::new(Duration::from_secs(60));
        assert_eq!(action.admit(|| 1).unwrap(), 1);
        action.abandon();
        let refused = action.admit(|| panic!("sent after abandon")).unwrap_err();
        assert_eq!(
            crate::input::foreground::error_code(&refused),
            Some(crate::input::foreground::CODE_TIMEOUT)
        );

        let expired = Action::new(Duration::ZERO);
        expired
            .admit(|| panic!("sent after the deadline"))
            .unwrap_err();
    }

    #[test]
    fn abandon_waits_for_a_send_under_way() {
        let action = Action::new(Duration::from_secs(60));
        let (started, sending) = std::sync::mpsc::channel();
        let worker = {
            let action = action.clone();
            std::thread::spawn(move || {
                action
                    .admit(|| {
                        started.send(()).unwrap();
                        std::thread::sleep(Duration::from_millis(200));
                        Instant::now()
                    })
                    .unwrap()
            })
        };
        sending.recv().unwrap();
        action.abandon();
        let abandoned_at = Instant::now();
        assert!(worker.join().unwrap() <= abandoned_at);
    }

    #[test]
    fn once_an_action_reads_abandoned_it_admits_nothing() {
        // The window this guards is a race, so take it many times.
        for _ in 0..50 {
            let action = Action::new(Duration::from_secs(60));
            let abandoner = action
                .admit(|| {
                    let abandoner = {
                        let action = action.clone();
                        std::thread::spawn(move || action.abandon())
                    };
                    while !action.is_abandoned() {
                        std::thread::yield_now();
                    }
                    abandoner
                })
                .unwrap();
            action
                .admit(|| panic!("sent after the action read abandoned"))
                .unwrap_err();
            abandoner.join().unwrap();
        }
    }

    #[test]
    fn abandoned_reads_true_only_once_fenced_sockets_are_shut() {
        use std::io::Write;
        for _ in 0..50 {
            let (mut socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
            let action = Action::new(Duration::from_secs(60));
            action.fence(&socket).unwrap();
            let abandoner = {
                let action = action.clone();
                std::thread::spawn(move || action.abandon())
            };
            while !action.is_abandoned() {
                std::thread::yield_now();
            }
            assert!(socket.write_all(b"late").is_err());
            abandoner.join().unwrap();
        }
    }

    #[test]
    fn a_held_press_keeps_its_socket_until_its_release_is_out() {
        use std::io::{Read, Write};
        let (mut socket, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let action = Action::new(Duration::from_secs(60));
        action.fence(&socket).unwrap();
        action
            .admit_hold(|| socket.write_all(b"press "))
            .unwrap()
            .unwrap();
        action.abandon();
        action
            .admit_hold(|| panic!("pressed after abandon"))
            .unwrap_err();
        socket.write_all(b"release").unwrap();
        action.end_hold();
        assert!(socket.write_all(b"late").is_err());
        let mut sent = String::new();
        peer.read_to_string(&mut sent).unwrap();
        assert_eq!(sent, "press release");
    }

    #[test]
    fn a_press_refused_after_abandon_keeps_the_earlier_hold() {
        let mut phase = Phase::default();
        assert!(phase.hold());
        phase.abandoned = true;
        assert!(!phase.hold());
        assert!(phase.holding, "the earlier release still needs the socket");
    }

    #[test]
    fn abandon_shuts_a_fenced_socket_without_waiting_for_a_wedged_send() {
        for hold in [false, true] {
            abandon_a_wedged_send(hold);
        }
    }

    fn abandon_a_wedged_send(hold: bool) {
        use std::io::Write;
        let (mut socket, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let action = Action::new(Duration::from_secs(60));
        action.fence(&socket).unwrap();
        let (started, sending) = std::sync::mpsc::channel();
        let worker = {
            let action = action.clone();
            std::thread::spawn(move || {
                let send = || {
                    started.send(()).unwrap();
                    loop {
                        if let Err(error) = socket.write_all(&[0; 65536]) {
                            return error;
                        }
                    }
                };
                if hold {
                    action.admit_hold(send)
                } else {
                    action.admit(send)
                }
            })
        };
        sending.recv().unwrap();
        let abandoning = Instant::now();
        action.abandon();
        assert!(abandoning.elapsed() < Duration::from_secs(5));
        assert!(worker.join().unwrap().is_ok());
        drop(peer);
    }

    #[test]
    fn a_socket_fenced_after_abandon_is_shut_at_once() {
        use std::io::{Read, Write};
        let (mut socket, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let action = Action::new(Duration::from_secs(60));
        action.abandon();
        action.fence(&socket).unwrap();
        assert!(socket.write_all(b"late").is_err());
        assert_eq!(peer.read(&mut [0; 4]).unwrap(), 0);
    }

    fn sending_worker(
        sent: Arc<std::sync::atomic::AtomicUsize>,
    ) -> impl FnOnce(Request<'_>) -> Result<()> {
        move |req| {
            for _ in 0..50 {
                req.admit(|| sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst))?;
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_timed_out_input_worker_sends_nothing_more() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let sent = Arc::new(AtomicUsize::new(0));
        let result = spawn_blocking_bounded(
            "test input",
            Duration::from_millis(100),
            sending_worker(sent.clone()),
        )
        .await
        .unwrap();
        assert!(result.is_err());
        let at_timeout = sent.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(sent.load(Ordering::SeqCst), at_timeout);
    }

    #[tokio::test]
    async fn an_input_worker_whose_caller_was_dropped_sends_nothing_more() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let sent = Arc::new(AtomicUsize::new(0));
        let call = spawn_blocking_bounded(
            "test input",
            Duration::from_secs(60),
            sending_worker(sent.clone()),
        );
        assert!(tokio::time::timeout(Duration::from_millis(100), call)
            .await
            .is_err());
        let at_drop = sent.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(sent.load(Ordering::SeqCst) <= at_drop + 1);
    }

    #[test]
    fn a_nested_worker_keeps_the_outer_deadline_and_its_timeout_ends_the_outer_call() {
        let outer = Action::new(Duration::from_millis(100));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let started = Instant::now();
        let inner = runtime
            .block_on(outer.run_bounded("inner", Duration::from_secs(60), |_| {
                std::thread::sleep(Duration::from_millis(400));
                Ok(())
            }))
            .unwrap();
        assert!(inner.is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
        outer
            .admit(|| panic!("the outer call sent after its inner worker timed out"))
            .unwrap_err();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cleanup_that_outlives_a_timed_out_worker_ends_before_the_next_call() {
        use cua_driver_core::lanes::DesktopCall;
        let events = Arc::new(Mutex::new(Vec::new()));
        let cleanup = Arc::new(Mutex::new(None));
        let call_1 = {
            let events = events.clone();
            let cleanup = cleanup.clone();
            DesktopCall::acquire()
                .await
                .unwrap()
                .scope(spawn_blocking_bounded(
                    "call 1",
                    Duration::from_millis(50),
                    move |req| {
                        std::thread::sleep(Duration::from_millis(100));
                        let action = req.action.unwrap().clone();
                        *cleanup.lock().unwrap() = Some(std::thread::spawn(move || {
                            let _desktop = action;
                            std::thread::sleep(Duration::from_millis(300));
                            events.lock().unwrap().push("call 1 released its press");
                        }));
                        Ok(())
                    },
                ))
                .await
                .unwrap()
        };
        assert!(call_1.is_err());
        DesktopCall::acquire()
            .await
            .unwrap()
            .scope(async { events.lock().unwrap().push("call 2 pressed") })
            .await;
        if let Some(cleanup) = cleanup.lock().unwrap().take() {
            cleanup.join().unwrap();
        }
        assert_eq!(
            *events.lock().unwrap(),
            ["call 1 released its press", "call 2 pressed"]
        );
    }

    #[test]
    fn a_nested_worker_shares_the_outer_action() {
        let outer = Action::new(Duration::from_secs(60));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let inner = runtime
            .block_on(outer.run_bounded("inner", Duration::from_secs(60), |req| {
                Ok(req.action.unwrap().clone())
            }))
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&inner, &outer));
        assert_eq!(outer.admit(|| 1).unwrap(), 1);
    }
}

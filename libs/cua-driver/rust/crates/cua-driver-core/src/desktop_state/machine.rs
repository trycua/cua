// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The state of one physical desktop while the driver works behind the user,
//! shared by all registries. Native notices and the focus loan sit behind one
//! lock and one condition. What only one OS has to guard, its own crate keeps.
//!
//! A notice is a reason to re-read the native fact, never proof of input
//! delivery. No platform call, client callback or I/O runs under the lock.
//! See cua-driver-live/models/desktop_state.tla for the admission/cleanup boundary.

use super::loan::Loan;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tokio::sync::{watch, Notify};

/// Structural events kept for a reader that falls behind.
const JOURNAL: usize = 128;
/// A client can start menus that it never ends.
const MAX_MUTED_MENUS: usize = 64;

/// Zero denotes a field the OS could not supply (e.g. process activation
/// before a key-window notification). Unknown fields never prove identity.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub pid: u32,
    pub id: u64,
}

impl Window {
    /// A notice can retire a hint or prompt a native readback. PID lookup
    /// can fail after destruction. A known different PID always wins.
    pub(super) fn matches_notice(self, notice: Window) -> bool {
        if notice.id == 0 {
            return notice.pid != 0 && self.pid == notice.pid;
        }
        self.id == notice.id && (self.pid == 0 || notice.pid == 0 || self.pid == notice.pid)
    }

    /// Require a live owner match. A sibling or popup can legitimately
    /// gain focus and must be left alone.
    pub fn can_restore(self, prior: Self, active: Self) -> bool {
        let known = |w: Self| w.pid != 0 && w.id != 0;
        known(self) && known(prior) && prior.id != self.id && self == active
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Focus(Window),
    Open(Window),
    Close(Window),
    Configure(Window),
    /// The native window inventory or its stacking order changed.
    WindowList,
    Modal(Window),
    Menu(Window, bool),
    Paint(u64),
    Cursor,
    Connected,
    Disconnected,
}

/// Epoch is the revision of desktop structure. Sequence also advances for
/// repaint and cursor wakes. Only the former can invalidate a native proof.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DesktopSnapshot {
    /// Native structural notifications are available. Without them an
    /// explicit wait still needs its bounded native readback.
    pub connected: bool,
    pub epoch: u64,
    pub sequence: u64,
    pub focus: Option<Window>,
    pub focus_epoch: u64,
    pub windows_epoch: u64,
    pub menu: Option<Window>,
    pub paint: Option<(u64, u64)>,
}

#[derive(Default)]
pub(super) struct State {
    pub(super) view: DesktopSnapshot,
    /// Structural events alone. No pixels, AX data, strings or caller tokens.
    pub(super) changes: VecDeque<(u64, Instant, Event)>,
    pub(super) loan: Option<Loan>,
    /// The thread that expires and restores loans runs.
    pub(super) timer: bool,
    filter: Filter,
    /// Every normal window on screen, kept current from the last full list by
    /// the notices since. `None` once a notice did not say which window.
    listed: Option<HashSet<u64>>,
    /// Starts the native feed for a target.
    feeder: Option<fn(Window)>,
    /// The source whose end is the desktop's. Zero is none.
    source: u64,
    /// The last id given to a source.
    sources: u64,
    /// The single live native-source thread currently running or draining.
    live_source: Option<LiveSource>,
    /// Latest queued replacement to launch once `live_source` exits.
    pending_source: Option<PendingSource>,
}

impl State {
    fn covers_scope(&self, scope: u32) -> bool {
        if self
            .pending_source
            .as_ref()
            .is_some_and(|pending| pending.id == self.source && pending.scope == scope)
        {
            return true;
        }
        self.live_source.as_ref().is_some_and(|live| {
            live.id == self.source
                && live.scope == scope
                && matches!(
                    live.phase,
                    SourcePhase::Starting { .. }
                        | SourcePhase::Running(_)
                        | SourcePhase::Backoff(_)
                )
        })
    }
}

impl State {
    fn apply(&mut self, event: Event) {
        let view = &mut self.view;
        view.sequence += 1;
        match event {
            Event::Paint(window) => return view.paint = Some((window, view.sequence)),
            Event::Cursor => return,
            _ => view.epoch += 1,
        }
        let epoch = view.epoch;
        match (event, &mut self.listed) {
            (Event::Open(w) | Event::Modal(w), Some(listed)) if w.id != 0 => {
                listed.insert(w.id);
            }
            (Event::Close(w), Some(listed)) => {
                listed.remove(&w.id);
            }
            (Event::Open(_) | Event::Modal(_) | Event::WindowList | Event::Disconnected, _) => {
                self.listed = None;
            }
            _ => {}
        }
        match event {
            Event::Focus(window) => {
                view.focus = (window != Window::default()).then_some(window);
                view.focus_epoch = epoch;
            }
            Event::Open(_) | Event::Modal(_) | Event::WindowList => view.windows_epoch = epoch,
            Event::Menu(window, true) => view.menu = Some(window),
            Event::Menu(window, false) => {
                view.menu = view.menu.filter(|m| !m.matches_notice(window))
            }
            Event::Close(window) => {
                view.windows_epoch = epoch;
                view.menu = view.menu.filter(|m| !m.matches_notice(window));
                view.paint = view.paint.filter(|&(id, _)| id != window.id);
                if view.focus.is_some_and(|f| f.matches_notice(window)) {
                    (view.focus, view.focus_epoch) = (None, epoch);
                }
            }
            Event::Disconnected => {
                *view = DesktopSnapshot {
                    epoch,
                    sequence: view.sequence,
                    focus_epoch: epoch,
                    windows_epoch: epoch,
                    ..Default::default()
                }
            }
            Event::Connected => view.connected = true,
            Event::Configure(_) | Event::Paint(_) | Event::Cursor => {}
        }
        if self.changes.len() == JOURNAL {
            self.changes.pop_front();
        }
        self.changes.push_back((epoch, Instant::now(), event));
        if let Some(loan) = &mut self.loan {
            loan.observe(event, epoch);
        }
    }
}

#[derive(Default)]
pub struct DesktopState {
    /// The one generation clock of the driver's own activations. Odd while
    /// the user's desktop is isolated from the driver's work. A right to undo
    /// lasts for the era it was armed in.
    era: AtomicU64,
    state: Mutex<State>,
    pub(super) changed: Condvar,
    pub(super) wake: Notify,
    /// Single-flight background dispatcher for non-blocking read-only
    /// `observe_target` requests.
    observe: Arc<ObserveDispatcher>,
}

impl Drop for DesktopState {
    fn drop(&mut self) {
        self.observe.shutdown();
    }
}

static DESKTOP: OnceLock<DesktopState> = OnceLock::new();

pub fn desktop() -> &'static DesktopState {
    DESKTOP.get_or_init(DesktopState::default)
}

/// The desktop while it is isolated. An idle foreground action never
/// initializes the machine, takes its lock or moves its clock.
pub(super) fn isolated() -> Option<&'static DesktopState> {
    DESKTOP.get().filter(|desktop| desktop.is_isolated())
}

/// The desktop once initialized, without creating it or requiring isolation.
pub(super) fn initialized() -> Option<&'static DesktopState> {
    DESKTOP.get()
}

pub(super) fn unpoisoned<T>(locked: Result<T, PoisonError<T>>) -> T {
    locked.unwrap_or_else(PoisonError::into_inner)
}

impl DesktopState {
    pub(super) fn is_isolated(&self) -> bool {
        self.era() % 2 == 1
    }

    pub(super) fn era(&self) -> u64 {
        self.era.load(Ordering::SeqCst)
    }

    /// Isolate the desktop, and answer the era that lasts until the driver
    /// activates an app or hands the desktop over.
    pub(super) fn enter(&self) -> u64 {
        self.era.fetch_or(1, Ordering::SeqCst) | 1
    }

    /// End every right to undo, together with isolation when `leave`.
    pub(super) fn end_era(&self, leave: bool) {
        let step = if leave { 1 } else { 2 };
        let next = |era: u64| (era % 2 == 1).then_some(era + step);
        let _ = self
            .era
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, next);
    }

    /// The driver itself activates an app now, possibly outside the input
    /// lane. That cancels watches but drains nobody else's loan.
    pub fn note_activation(&self) {
        self.end_era(false);
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, State> {
        unpoisoned(self.state.lock())
    }

    pub(super) fn notify(&self) {
        self.changed.notify_all();
        self.wake.notify_waiters();
    }

    pub fn snapshot(&self) -> DesktopSnapshot {
        self.lock().view
    }

    /// The feeder and native send admission share this linearization point.
    ///
    /// While a native source managed by [`Self::feed`] is active, `DesktopState`
    /// owns [`Event::Connected`] and [`Event::Disconnected`] transitions so the
    /// `Running => connected` invariant cannot be broken externally.
    pub fn publish(&self, event: Event) {
        let mut state = self.lock();
        if matches!(event, Event::Connected | Event::Disconnected) && state.source != 0 {
            return;
        }
        state.apply(event);
        drop(state);
        self.notify();
    }

    /// The one bounded wait. Reads first, again whenever `mark` of the view
    /// moves and at least each `tick`, and a last time at `deadline`, even
    /// when notices are missing or coalesced. The view is taken before the
    /// read, so a notice that races the read is not slept through.
    fn wait<T>(
        &self,
        deadline: Instant,
        tick: impl Fn(&DesktopSnapshot) -> Duration,
        mark: fn(&DesktopSnapshot) -> u64,
        mut read: impl FnMut(DesktopSnapshot) -> Option<T>,
    ) -> Option<T> {
        loop {
            let before = self.snapshot();
            let expired = Instant::now() >= deadline;
            if let Some(value) = read(before) {
                return Some(value);
            }
            if expired {
                return None;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let left = left.min(tick(&before));
            let unmoved = |s: &mut State| mark(&s.view) == mark(&before);
            drop(unpoisoned(self.changed.wait_timeout_while(
                self.lock(),
                left,
                unmoved,
            )));
        }
    }

    /// Read again on every notice, also of a repaint or the cursor.
    pub fn until<T>(
        &self,
        deadline: Instant,
        read: impl FnMut(DesktopSnapshot) -> Option<T>,
    ) -> Option<T> {
        self.wait(deadline, |_| Duration::MAX, |s| s.sequence, read)
    }

    /// Read again on every structural change, and at least each `tick`, for a
    /// native fact whose own notification can be missing or coalesced.
    pub fn poll<T>(
        &self,
        deadline: Instant,
        tick: Duration,
        mut read: impl FnMut() -> Option<T>,
    ) -> Option<T> {
        self.wait(deadline, |_| tick, |s| s.epoch, |_| read())
    }

    /// [`Self::poll`] for a native fact that the feed usually announces. A
    /// connected feed re-reads on its notices, and each `missed` in case the
    /// target sent none. Without a feed nothing announces the fact, so it is
    /// re-read each `unfed`.
    pub fn await_fact<T>(
        &self,
        deadline: Instant,
        unfed: Duration,
        missed: Duration,
        mut read: impl FnMut() -> Option<T>,
    ) -> Option<T> {
        let tick = |s: &DesktopSnapshot| if s.connected { missed } else { unfed };
        self.wait(deadline, tick, |s| s.epoch, |_| read())
    }

    /// Readback is mandatory even when an event names the desired target.
    /// A cached match from before the request cannot complete the wait.
    pub fn confirm(&self, deadline: Instant, mut matches: impl FnMut() -> bool) -> bool {
        self.poll(deadline, Duration::MAX, || matches().then_some(()))
            .is_some()
    }

    /// Require a fresh matching notification and native readback. When
    /// events are coalesced or unavailable only a final positive read can
    /// establish focus. The timeout itself never establishes success.
    pub fn confirm_focus(
        &self,
        before: DesktopSnapshot,
        target: Window,
        deadline: Instant,
        mut read: impl FnMut() -> bool,
    ) -> bool {
        let due = |now: DesktopSnapshot| {
            let noticed = now.focus_epoch > before.focus_epoch
                && now.focus.is_some_and(|w| target.matches_notice(w));
            noticed || Instant::now() >= deadline
        };
        let read = |now| (due(now) && read()).then_some(());
        self.wait(deadline, |_| Duration::MAX, |s| s.epoch, read)
            .is_some()
    }

    /// Park until the desktop's structure is past `epoch` or `deadline`
    /// passes: one turn of a loop that read the epoch before its own facts.
    pub fn changed_after(&self, epoch: u64, deadline: Instant) {
        let changed = |s: DesktopSnapshot| (s.epoch != epoch).then_some(());
        self.wait(deadline, |_| Duration::MAX, |s| s.epoch, changed);
    }

    /// Async equivalent for a caller that has already sampled its predicate.
    /// A timeout still lets the caller retry explicit accessibility conditions
    /// on applications that do not publish changes.
    pub async fn changed_since(&self, before: DesktopSnapshot, limit: Duration) {
        let changed = self.wake.notified();
        if self.snapshot().sequence == before.sequence {
            let _ = tokio::time::timeout(limit, changed).await;
        }
    }

    /// Sleep up to `limit`, waking sooner when the window list or the focus
    /// changed after `before`, but never before `floor`, so a burst of events
    /// cannot make the caller scan the desktop back to back. Without a
    /// connected watcher this is a plain sleep.
    pub async fn windows_changed_since(
        &self,
        before: DesktopSnapshot,
        limit: Duration,
        floor: Duration,
    ) {
        if !before.connected {
            return tokio::time::sleep(limit).await;
        }
        let floor = tokio::time::Instant::now() + limit.min(floor);
        let changed = async {
            let mut seen = before;
            self.moved(&mut seen, |s| (s.windows_epoch, s.focus_epoch))
                .await;
            tokio::time::sleep_until(floor).await;
        };
        let _ = tokio::time::timeout(limit, changed).await;
    }

    /// Wait until the desktop's structure is past `seen`, which follows the
    /// view. Cursor and paint traffic does not count. On a desktop without
    /// native notifications this ends after `fallback`, however much repaints.
    pub async fn structure_changed(&self, seen: &mut DesktopSnapshot, fallback: Duration) {
        let connected = seen.connected;
        let changed = self.moved(seen, |s| s.epoch);
        if connected {
            changed.await;
        } else {
            let _ = tokio::time::timeout(fallback, changed).await;
        }
    }

    /// Follow the view from `seen` until `mark` of it moves. Cancel-safe.
    async fn moved<M: PartialEq>(
        &self,
        seen: &mut DesktopSnapshot,
        mark: fn(&DesktopSnapshot) -> M,
    ) {
        let before = mark(seen);
        while mark(seen) == before {
            self.changed_since(*seen, Duration::MAX).await;
            *seen = self.snapshot();
        }
    }

    /// A reason to sample the UI again. A paint belongs to the specific
    /// surface. A menu or new window may belong to a sibling of that surface.
    /// Neither notification establishes that the action succeeded.
    pub fn reaction_since(&self, before: DesktopSnapshot, target: Window, end: Instant) -> bool {
        let painted = |(id, seq)| target.id != 0 && id == target.id && seq > before.sequence;
        self.snapshot().paint.is_some_and(painted)
            || self.change_since(before.epoch, end, target.pid).is_some()
    }

    pub fn change_since(&self, epoch: u64, until: Instant, pid: u32) -> Option<Event> {
        self.lock().changes.iter().find_map(|&(at, time, event)| {
            (at > epoch
                && time <= until
                && matches!(event,
                    Event::Open(w) | Event::Close(w) | Event::Modal(w) | Event::Menu(w, true)
                        if w.pid == pid && pid != 0
                ))
            .then_some(event)
        })
    }

    /// Return every `Open` or `Modal` window with a nonzero id published
    /// strictly after `epoch`, together with whether the caller should fall
    /// back to a full scan because the journal wrapped past `epoch + 1` or
    /// recorded a `WindowList`, `Disconnected`, or zero-id `Open`/`Modal`
    /// transition.
    pub fn window_events_since(&self, epoch: u64) -> (Vec<Window>, bool) {
        let state = self.lock();
        let mut needs_full_scan = if let Some(&(first, _, _)) = state.changes.front() {
            first > epoch.saturating_add(1)
        } else {
            state.view.epoch > epoch
        };
        let mut opened = Vec::new();
        for &(at, _, event) in &state.changes {
            if at <= epoch {
                continue;
            }
            match event {
                Event::Open(w) | Event::Modal(w) if w.id != 0 => opened.push(w),
                Event::Open(_) | Event::Modal(_) | Event::WindowList | Event::Disconnected => {
                    needs_full_scan = true;
                }
                _ => {}
            }
        }
        (opened, needs_full_scan)
    }

    /// Return ordered nonzero-id window lifecycle events (`true` for
    /// `Open`/`Modal`, `false` for `Close`) published strictly after `epoch`,
    /// paired with the snapshot read under the same lock. Returns `None` when
    /// disconnected, when the journal wrapped past `epoch + 1`, or when any
    /// `WindowList`, `Disconnected`, or zero-id `Open`/`Modal` event requires
    /// a full window-list scan.
    pub fn window_lifecycle_since(
        &self,
        epoch: u64,
    ) -> Option<(DesktopSnapshot, Vec<(Window, bool)>)> {
        let state = self.lock();
        if !state.view.connected {
            return None;
        }
        let wrapped = if let Some(&(first, _, _)) = state.changes.front() {
            first > epoch.saturating_add(1)
        } else {
            state.view.epoch > epoch
        };
        if wrapped {
            return None;
        }
        let mut events = Vec::new();
        for &(at, _, event) in &state.changes {
            if at <= epoch {
                continue;
            }
            match event {
                Event::Open(w) | Event::Modal(w) if w.id != 0 => events.push((w, true)),
                Event::Close(w) if w.id != 0 => events.push((w, false)),
                Event::Open(_) | Event::Modal(_) | Event::WindowList | Event::Disconnected => {
                    return None;
                }
                _ => {}
            }
        }
        Some((state.view, events))
    }

    /// Only the native callback for this particular subscription may mark
    /// its frames ready. A global paint for a reused id cannot wake it.
    pub fn surface(&'static self, window: u64) -> (Repaint, watch::Receiver<u64>) {
        let (frames, updates) = watch::channel(0);
        let repaint = Repaint {
            desktop: self,
            window,
            frames,
        };
        (repaint, updates)
    }
}

/// The publishing half of one live surface, not a global frame cache.
#[derive(Clone)]
pub struct Repaint {
    desktop: &'static DesktopState,
    window: u64,
    frames: watch::Sender<u64>,
}

impl Repaint {
    pub fn publish(&self) {
        self.desktop.publish(Event::Paint(self.window));
        self.frames.send_modify(|n| *n += 1);
    }

    pub async fn closed(&self) {
        self.frames.closed().await;
    }
}

// ── The native source ────────────────────────────────────────────────────────

/// Rounded `(x, y, width, height)` of a window the user can see.
pub type Bounds = (i32, i32, i32, i32);
type Stop = Box<dyn FnOnce() + Send>;

type SourceRun = Box<dyn FnOnce(Ready) + Send + 'static>;

const REPORT_PENDING: u8 = 0;
const REPORT_DISCONNECTED: u8 = 1;
const REPORT_CONNECTED: u8 = 2;

enum SourcePhase {
    /// Setup thread is running and has not installed a `stop` callback yet.
    /// Callers never synchronously `.join()` a source in this phase.
    Starting {
        started_at: Instant,
        timed_out: bool,
    },
    /// `Ready::up(true, stop)` installed `stop` while this source generation
    /// was current. Never entered with `connected == false`.
    Running(Stop),
    /// A subscription attempt failed transiently; native resources were torn
    /// down, callers were notified disconnected, and the thread is sleeping
    /// on `stop` until its next bounded backoff retry.
    Backoff(Stop),
    /// `stop()` has been taken/invoked and the thread is draining to exit.
    Stopping,
}

/// The single live native subscription thread behind the journal.
struct LiveSource {
    id: u64,
    scope: u32,
    phase: SourcePhase,
    reported: Arc<AtomicU8>,
    /// Populated once `thread::Builder::spawn` returns; `None` only in the brief
    /// window before the handle is stored or after a caller takes it to join.
    thread: Option<JoinHandle<()>>,
}

/// Latest replacement source queued while an earlier thread is still draining
/// or stalled during setup.
struct PendingSource {
    name: String,
    id: u64,
    scope: u32,
    reported: Arc<AtomicU8>,
    run: SourceRun,
}

type PendingObserve = (fn(Window), Window, u64);

#[derive(Default)]
struct ObserveQueue {
    pending: Option<PendingObserve>,
    running: bool,
    shutdown: bool,
}

#[derive(Default)]
struct ObserveDispatcher {
    watch_epoch: Arc<AtomicU64>,
    queue: Mutex<ObserveQueue>,
}

impl ObserveDispatcher {
    fn cancel_pending(&self) {
        let mut queue = unpoisoned(self.queue.lock());
        self.watch_epoch.fetch_add(1, Ordering::AcqRel);
        queue.pending = None;
    }

    fn shutdown(&self) {
        let mut queue = unpoisoned(self.queue.lock());
        self.watch_epoch.fetch_add(1, Ordering::AcqRel);
        queue.shutdown = true;
        queue.pending = None;
    }

    fn record_pending(&self, feeder: fn(Window), target: Window) -> bool {
        let mut queue = unpoisoned(self.queue.lock());
        if queue.shutdown {
            return false;
        }
        let generation = self.watch_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        queue.pending = Some((feeder, target, generation));
        if queue.running {
            false
        } else {
            queue.running = true;
            true
        }
    }

    fn enqueue(self: &Arc<Self>, feeder: fn(Window), target: Window) {
        if !self.record_pending(feeder, target) {
            return;
        }
        let dispatcher = Arc::clone(self);
        if let Err(error) = thread::Builder::new()
            .name("cua-desktop-watch".into())
            .spawn(move || dispatcher.run_loop())
        {
            let mut queue = unpoisoned(self.queue.lock());
            queue.running = false;
            queue.pending = None;
            tracing::debug!(%error, "could not spawn background desktop watch worker");
        }
    }

    fn run_loop(self: Arc<Self>) {
        self.run_loop_with(|| crate::tool::DesktopLease::try_claim().is_some());
    }

    fn run_loop_with(self: Arc<Self>, can_claim_lane: impl Fn() -> bool) {
        loop {
            let (feeder, target, generation) = {
                let mut queue = unpoisoned(self.queue.lock());
                if queue.shutdown {
                    queue.running = false;
                    queue.pending = None;
                    return;
                }
                match queue.pending.take() {
                    Some(item) => item,
                    None => {
                        queue.running = false;
                        return;
                    }
                }
            };
            if self.watch_epoch.load(Ordering::Acquire) != generation {
                continue;
            }
            if !can_claim_lane() {
                continue;
            }
            if self.watch_epoch.load(Ordering::Acquire) != generation {
                continue;
            }
            let _ctx = ObserveContextGuard::enter(Arc::clone(&self.watch_epoch), generation);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| feeder(target)));
        }
    }
}

struct ObserveContext {
    epoch: Arc<AtomicU64>,
    generation: u64,
}

thread_local! {
    static CURRENT_OBSERVE: RefCell<Option<ObserveContext>> = const { RefCell::new(None) };
}

struct ObserveContextGuard {
    previous: Option<ObserveContext>,
}

impl ObserveContextGuard {
    fn enter(epoch: Arc<AtomicU64>, generation: u64) -> Self {
        let previous = CURRENT_OBSERVE.with(|slot| {
            slot.borrow_mut()
                .replace(ObserveContext { epoch, generation })
        });
        Self { previous }
    }
}

impl Drop for ObserveContextGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        CURRENT_OBSERVE.with(|slot| {
            *slot.borrow_mut() = previous;
        });
    }
}

/// A source thread's report that it has subscribed.
///
/// Dropping `Ready` without calling [`Self::up`] or [`Self::backoff`] signals
/// immediately that the source failed to start and is draining, so synchronous
/// `feed()` waiters do not wait through the remainder of teardown.
pub struct Ready {
    desktop: &'static DesktopState,
    id: u64,
    reported: bool,
}

impl Ready {
    /// Whether this source generation is still the active, starting source.
    ///
    /// Source threads can poll this between optional setup steps to abandon
    /// remaining work early once a caller has switched scopes or torn down the
    /// subscription.
    pub fn is_current(&self) -> bool {
        self.desktop.is_source_current(self.id)
    }
    /// Report whether every required notice is covered, and how to end the
    /// source. `false` means the source was superseded—or reported
    /// `connected == false`, which never latches `SourcePhase::Running` and
    /// instead abandons the source immediately—so the caller must tear down
    /// and return instead of parking.
    ///
    /// A setup thread that finishes after a caller's wait elapsed (or after a
    /// non-blocking `observe_target` launch) still installs itself cleanly when
    /// its generation remains current.
    pub fn up(mut self, connected: bool, stop: impl FnOnce() + Send + 'static) -> bool {
        self.reported = true;
        if !connected {
            self.desktop.abandon_source(self.id);
            drop(stop);
            return false;
        }
        self.desktop.install_source(self.id, Box::new(stop))
    }

    /// Enter a retryable disconnected backoff phase after tearing down any
    /// partially initialized native observer.
    ///
    /// Immediately reports disconnected so synchronous `feed()` waiters wake
    /// with `false` without latching `SourcePhase::Running`. `stop` must wake
    /// the caller's backoff wait promptly when this source is stopped or
    /// superseded. Returns `None` if this generation is no longer current.
    pub fn backoff(mut self, stop: impl FnOnce() + Send + 'static) -> Option<Retry> {
        self.reported = true;
        if self.desktop.enter_backoff(self.id, Box::new(stop)) {
            Some(Retry {
                desktop: self.desktop,
                id: self.id,
                resumed: false,
            })
        } else {
            None
        }
    }
}

/// Token held by a source thread while waiting out a retryable backoff delay.
///
/// Dropping `Retry` without calling [`Self::begin`] abandons the source cleanly.
pub struct Retry {
    desktop: &'static DesktopState,
    id: u64,
    resumed: bool,
}

impl Retry {
    /// Transition this source from backoff back to starting a fresh attempt.
    /// Returns `None` if the source was stopped or superseded while waiting.
    pub fn begin(mut self) -> Option<Ready> {
        self.resumed = true;
        if self.desktop.begin_retry(self.id) {
            Some(Ready {
                desktop: self.desktop,
                id: self.id,
                reported: false,
            })
        } else {
            None
        }
    }
}

impl Drop for Retry {
    fn drop(&mut self) {
        if !self.resumed {
            self.desktop.abandon_source(self.id);
        }
    }
}

impl Drop for Ready {
    fn drop(&mut self) {
        if !self.reported {
            self.desktop.abandon_source(self.id);
        }
    }
}

/// Disconnects the desktop as its source's thread ends, also by a panic, and
/// launches any queued replacement once this thread exits.
struct SourceEnd(&'static DesktopState, u64);

impl Drop for SourceEnd {
    fn drop(&mut self) {
        let (exited_live, next_to_spawn) = {
            let mut state = self.0.lock();
            let exited_live = if state.live_source.as_ref().is_some_and(|l| l.id == self.1) {
                state.live_source.take()
            } else {
                None
            };
            if state.source == self.1 {
                state.source = 0;
                self.0.set_connected(&mut state, false);
            }
            let pending = if state.live_source.is_none() {
                state.pending_source.take()
            } else {
                None
            };
            if let Some(ref next) = pending {
                state.live_source = Some(LiveSource {
                    id: next.id,
                    scope: next.scope,
                    phase: SourcePhase::Starting {
                        started_at: Instant::now(),
                        timed_out: false,
                    },
                    reported: Arc::clone(&next.reported),
                    thread: None,
                });
            }
            (exited_live, pending)
        };
        drop(exited_live);
        if let Some(pending) = next_to_spawn {
            self.0.spawn_reserved_source(pending);
        }
        self.0.notify();
    }
}

enum FeedAction {
    Return(bool),
    Wait {
        id: u64,
        reported: Arc<AtomicU8>,
        deadline: Instant,
    },
    Spawn {
        pending: PendingSource,
        reported: Arc<AtomicU8>,
        wait: Option<Duration>,
    },
    StopAndJoin {
        old_id: u64,
        stop: Stop,
        thread: Option<JoinHandle<()>>,
        new_id: u64,
        reported: Arc<AtomicU8>,
        wait: Option<Duration>,
    },
}

impl DesktopState {
    /// Registry construction only installs the hook. Start native services
    /// at the first authorized view or action, never on discovery.
    pub fn install(&self, feed: fn(Window)) {
        self.lock().feeder.get_or_insert(feed);
    }

    pub(super) fn cancel_pending_observe(&self) {
        self.observe.cancel_pending();
    }

    pub(super) fn watch(&self, target: Window) {
        self.observe.cancel_pending();
        let feeder = self.lock().feeder;
        if let Some(feed) = feeder {
            feed(target);
        }
    }

    /// A read can start or refresh the subscription asynchronously on a single-
    /// flight background worker without blocking the caller, and must never
    /// retarget a worker's AX feed while the lane or a focus loan is held.
    pub(super) fn observe_target(&self, target: Window) {
        let feeder = {
            let state = self.lock();
            if target.pid == 0 || state.loan.is_some() || state.covers_scope(target.pid) {
                return;
            }
            state.feeder
        };
        let Some(feeder) = feeder else {
            return;
        };
        let Some(_lease) = crate::tool::DesktopLease::try_claim() else {
            return;
        };
        drop(_lease);
        self.observe.enqueue(feeder, target);
    }

    fn current_observe_generation(&self) -> Option<u64> {
        CURRENT_OBSERVE.with(|slot| {
            slot.borrow()
                .as_ref()
                .filter(|ctx| Arc::ptr_eq(&ctx.epoch, &self.observe.watch_epoch))
                .map(|ctx| ctx.generation)
        })
    }

    fn is_source_current(&self, id: u64) -> bool {
        let state = self.lock();
        state.source == id
            && state.live_source.as_ref().is_some_and(|live| {
                live.id == id && matches!(live.phase, SourcePhase::Starting { .. })
            })
    }

    fn install_source(&self, id: u64, stop: Stop) -> bool {
        let rejected_stop = {
            let mut state = self.lock();
            let valid = state.source == id
                && state.live_source.as_ref().is_some_and(|live| {
                    live.id == id && matches!(live.phase, SourcePhase::Starting { .. })
                });
            if !valid {
                Some(stop)
            } else {
                let live = state.live_source.as_mut().expect("live_source checked");
                live.phase = SourcePhase::Running(stop);
                live.reported.store(REPORT_CONNECTED, Ordering::Release);
                self.set_connected(&mut state, true);
                None
            }
        };
        if let Some(stop) = rejected_stop {
            drop(stop);
            return false;
        }
        self.notify();
        true
    }

    fn enter_backoff(&self, id: u64, stop: Stop) -> bool {
        let (rejected_stop, notify) = {
            let mut state = self.lock();
            let valid = state.source == id
                && state.live_source.as_ref().is_some_and(|live| {
                    live.id == id && matches!(live.phase, SourcePhase::Starting { .. })
                });
            if !valid {
                let mut notify = false;
                if let Some(live) = state.live_source.as_mut().filter(|l| l.id == id) {
                    if matches!(live.phase, SourcePhase::Starting { .. }) {
                        live.phase = SourcePhase::Stopping;
                        let _ = live.reported.compare_exchange(
                            REPORT_PENDING,
                            REPORT_DISCONNECTED,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        );
                        notify = true;
                    }
                }
                (Some(stop), notify)
            } else {
                let live = state.live_source.as_mut().expect("live_source checked");
                live.phase = SourcePhase::Backoff(stop);
                live.reported.store(REPORT_DISCONNECTED, Ordering::Release);
                self.set_connected(&mut state, false);
                (None, true)
            }
        };
        let entered = rejected_stop.is_none();
        drop(rejected_stop);
        if notify {
            self.notify();
        }
        entered
    }

    fn begin_retry(&self, id: u64) -> bool {
        let old_stop = {
            let mut state = self.lock();
            let valid = state.source == id
                && state.live_source.as_ref().is_some_and(|live| {
                    live.id == id && matches!(live.phase, SourcePhase::Backoff(_))
                });
            if !valid {
                None
            } else {
                let live = state.live_source.as_mut().expect("live_source checked");
                let prev = std::mem::replace(
                    &mut live.phase,
                    SourcePhase::Starting {
                        started_at: Instant::now(),
                        // Keep background retries non-blocking for synchronous
                        // `feed()`/`watch()` callers; `install_source` still
                        // flips `connected = true` asynchronously on success.
                        timed_out: true,
                    },
                );
                // Replace the reported slot so earlier callers still observe
                // `REPORT_DISCONNECTED` while new waiters observe this attempt.
                live.reported = Arc::new(AtomicU8::new(REPORT_PENDING));
                match prev {
                    SourcePhase::Backoff(stop) => Some(stop),
                    _ => unreachable!("backoff phase checked"),
                }
            }
        };
        let resumed = old_stop.is_some();
        drop(old_stop);
        if resumed {
            self.notify();
        }
        resumed
    }

    fn abandon_source(&self, id: u64) {
        let mut notify = false;
        let dropped_stop = {
            let mut state = self.lock();
            let mut dropped_stop = None;
            if let Some(live) = state.live_source.as_mut().filter(|l| l.id == id) {
                match live.phase {
                    SourcePhase::Starting { .. } => {
                        live.phase = SourcePhase::Stopping;
                        let _ = live.reported.compare_exchange(
                            REPORT_PENDING,
                            REPORT_DISCONNECTED,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        );
                        notify = true;
                    }
                    SourcePhase::Backoff(_) => {
                        if let SourcePhase::Backoff(stop) =
                            std::mem::replace(&mut live.phase, SourcePhase::Stopping)
                        {
                            dropped_stop = Some(stop);
                        }
                        let _ = live.reported.compare_exchange(
                            REPORT_PENDING,
                            REPORT_DISCONNECTED,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        );
                        notify = true;
                    }
                    SourcePhase::Running(_) | SourcePhase::Stopping => {}
                }
            }
            if state.source == id {
                state.source = 0;
                self.set_connected(&mut state, false);
                notify = true;
            }
            dropped_stop
        };
        drop(dropped_stop);
        if notify {
            self.notify();
        }
    }

    fn spawn_reserved_source(&'static self, pending: PendingSource) {
        let PendingSource {
            name,
            id,
            reported,
            run,
            ..
        } = pending;
        match thread::Builder::new().name(name).spawn(move || {
            let _end = SourceEnd(self, id);
            run(Ready {
                desktop: self,
                id,
                reported: false,
            });
        }) {
            Ok(handle) => {
                let extra_handle = {
                    let mut state = self.lock();
                    if let Some(live) = state.live_source.as_mut().filter(|l| l.id == id) {
                        if live.thread.is_none() {
                            live.thread = Some(handle);
                            None
                        } else {
                            Some(handle)
                        }
                    } else {
                        Some(handle)
                    }
                };
                drop(extra_handle);
                self.notify();
            }
            Err(error) => {
                tracing::warn!(%error, "could not spawn desktop event source thread");
                self.fail_reserved_source(id, &reported);
            }
        }
    }

    fn fail_reserved_source(&self, id: u64, reported: &AtomicU8) {
        let _ = reported.compare_exchange(
            REPORT_PENDING,
            REPORT_DISCONNECTED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        let (failed_live, dropped_pending) = {
            let mut state = self.lock();
            let failed_live = if state.live_source.as_ref().is_some_and(|l| l.id == id) {
                state.live_source.take()
            } else {
                None
            };
            let dropped_pending = if state.live_source.is_none() {
                state.pending_source.take()
            } else {
                None
            };
            if let Some(ref next) = dropped_pending {
                let _ = next.reported.compare_exchange(
                    REPORT_PENDING,
                    REPORT_DISCONNECTED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
            let dropped_current = dropped_pending
                .as_ref()
                .is_some_and(|next| next.id == state.source);
            if state.source == id || dropped_current {
                state.source = 0;
                self.set_connected(&mut state, false);
            }
            (failed_live, dropped_pending)
        };
        drop(failed_live);
        drop(dropped_pending);
        self.notify();
    }

    fn join_stopping_source(&self, old_id: u64, mut thread: Option<JoinHandle<()>>) {
        loop {
            if let Some(handle) = thread.take() {
                let _ = handle.join();
                return;
            }
            let state = self.lock();
            match state.live_source.as_ref() {
                Some(live) if live.id == old_id => {
                    if live.thread.is_some() {
                        drop(state);
                        let mut state = self.lock();
                        if let Some(live) = state.live_source.as_mut().filter(|l| l.id == old_id) {
                            thread = live.thread.take();
                            continue;
                        }
                        return;
                    }
                    drop(unpoisoned(self.changed.wait(state)));
                }
                _ => return,
            }
        }
    }

    fn wait_for_source(&self, id: u64, reported: &AtomicU8, deadline: Instant) -> bool {
        let mut state = self.lock();
        loop {
            let status = reported.load(Ordering::Acquire);
            if status != REPORT_PENDING {
                return status == REPORT_CONNECTED;
            }
            let still_pending = state.pending_source.as_ref().is_some_and(|p| p.id == id);
            let still_starting = state
                .live_source
                .as_ref()
                .is_some_and(|l| l.id == id && matches!(l.phase, SourcePhase::Starting { .. }));
            if state.source != id || (!still_pending && !still_starting) {
                return reported.load(Ordering::Acquire) == REPORT_CONNECTED;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                if let Some(live) = state.live_source.as_mut() {
                    if let SourcePhase::Starting { timed_out, .. } = &mut live.phase {
                        *timed_out = true;
                    }
                }
                if state.source == id {
                    self.set_connected(&mut state, false);
                }
                return false;
            }
            state = unpoisoned(self.changed.wait_timeout(state, left)).0;
        }
    }

    /// Keep one native source running for `scope`, on a thread of its own,
    /// and report whether the desktop is subscribed.
    ///
    /// A running source for another scope is stopped and joined before the next
    /// starts. A source that is still starting (no `stop` callback installed
    /// yet) is never joined synchronously: callers for the same scope let it
    /// finish and self-install without spawning a duplicate, and callers for a
    /// different scope advance the generation and queue the latest replacement
    /// to run once the draining thread exits. `run` returns when its
    /// subscription ends.
    pub fn feed(
        &'static self,
        name: &str,
        scope: u32,
        wait: Duration,
        run: impl FnOnce(Ready) + Send + 'static,
    ) -> bool {
        let observe_gen = self.current_observe_generation();
        let sync_wait = observe_gen.is_none().then_some(wait);
        let mut dropped_pending: Option<PendingSource> = None;
        let mut run = Some(run);

        let action = {
            let mut state = self.lock();
            if let Some(generation) = observe_gen {
                if state.loan.is_some()
                    || self.observe.watch_epoch.load(Ordering::Acquire) != generation
                {
                    return state.view.connected;
                }
            }
            let running = state.source;
            let currently_connected = state.view.connected;
            let now = Instant::now();

            // Already pending for this exact scope.
            if let Some(pending) = state.pending_source.as_ref() {
                if pending.id == running && pending.scope == scope {
                    let reported = Arc::clone(&pending.reported);
                    let id = pending.id;
                    let live_stalled = match state.live_source.as_mut() {
                        Some(live) => match &mut live.phase {
                            SourcePhase::Starting {
                                started_at,
                                timed_out,
                            } => {
                                let expired = sync_wait.is_some_and(|w| {
                                    w.saturating_sub(started_at.elapsed()).is_zero()
                                });
                                if expired {
                                    *timed_out = true;
                                }
                                *timed_out || expired
                            }
                            SourcePhase::Running(_)
                            | SourcePhase::Backoff(_)
                            | SourcePhase::Stopping => false,
                        },
                        None => false,
                    };
                    match sync_wait {
                        Some(limit) if !live_stalled && !limit.is_zero() => FeedAction::Wait {
                            id,
                            reported,
                            deadline: now + limit,
                        },
                        _ => {
                            if live_stalled || sync_wait.is_some_and(|limit| limit.is_zero()) {
                                self.set_connected(&mut state, false);
                            }
                            FeedAction::Return(state.view.connected)
                        }
                    }
                } else {
                    self.plan_feed_transition(
                        &mut state,
                        name,
                        scope,
                        sync_wait,
                        now,
                        run.take().expect("run present"),
                        &mut dropped_pending,
                    )
                }
            } else if let Some(live) = state
                .live_source
                .as_mut()
                .filter(|l| l.id == running && l.scope == scope)
            {
                match &mut live.phase {
                    SourcePhase::Running(_) if currently_connected => FeedAction::Return(true),
                    // Public callers cannot break `Running => connected` because
                    // `Ready::up(false)` abandons the source and `publish`/`notice`
                    // ignore external `Connected`/`Disconnected` while a managed
                    // source is active; this avoids latching if state is mutated
                    // directly in tests.
                    SourcePhase::Running(_) => self.plan_feed_transition(
                        &mut state,
                        name,
                        scope,
                        sync_wait,
                        now,
                        run.take().expect("run present"),
                        &mut dropped_pending,
                    ),
                    SourcePhase::Backoff(_) => FeedAction::Return(false),
                    SourcePhase::Starting {
                        started_at,
                        timed_out,
                    } => {
                        let id = live.id;
                        let reported = Arc::clone(&live.reported);
                        let started = *started_at;
                        match sync_wait {
                            Some(limit) if !*timed_out => {
                                let left = limit.saturating_sub(started.elapsed());
                                if left.is_zero() {
                                    *timed_out = true;
                                    self.set_connected(&mut state, false);
                                    FeedAction::Return(false)
                                } else {
                                    FeedAction::Wait {
                                        id,
                                        reported,
                                        deadline: now + left,
                                    }
                                }
                            }
                            _ => FeedAction::Return(state.view.connected),
                        }
                    }
                    SourcePhase::Stopping => self.plan_feed_transition(
                        &mut state,
                        name,
                        scope,
                        sync_wait,
                        now,
                        run.take().expect("run present"),
                        &mut dropped_pending,
                    ),
                }
            } else {
                self.plan_feed_transition(
                    &mut state,
                    name,
                    scope,
                    sync_wait,
                    now,
                    run.take().expect("run present"),
                    &mut dropped_pending,
                )
            }
        };
        drop(dropped_pending);
        drop(run);

        let connected = match action {
            FeedAction::Return(connected) => return connected,
            FeedAction::Wait {
                id,
                reported,
                deadline,
            } => self.wait_for_source(id, &reported, deadline),
            FeedAction::Spawn {
                pending,
                reported,
                wait,
            } => {
                let id = pending.id;
                self.spawn_reserved_source(pending);
                match wait {
                    Some(limit) => self.wait_for_source(id, &reported, Instant::now() + limit),
                    None => return reported.load(Ordering::Acquire) == REPORT_CONNECTED,
                }
            }
            FeedAction::StopAndJoin {
                old_id,
                stop,
                thread,
                new_id,
                reported,
                wait,
            } => {
                stop();
                self.join_stopping_source(old_id, thread);
                match wait {
                    Some(limit) => self.wait_for_source(new_id, &reported, Instant::now() + limit),
                    None => return reported.load(Ordering::Acquire) == REPORT_CONNECTED,
                }
            }
        };
        if !connected && sync_wait.is_some() {
            tracing::warn!(name, "could not subscribe to desktop events");
        }
        connected
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_feed_transition(
        &self,
        state: &mut State,
        name: &str,
        scope: u32,
        sync_wait: Option<Duration>,
        now: Instant,
        run: impl FnOnce(Ready) + Send + 'static,
        dropped_pending: &mut Option<PendingSource>,
    ) -> FeedAction {
        // From here on, the end of the previous source is not the desktop's.
        state.sources += 1;
        let id = state.sources;
        state.source = id;
        let reported = Arc::new(AtomicU8::new(REPORT_PENDING));
        let pending = PendingSource {
            name: name.to_owned(),
            id,
            scope,
            reported: Arc::clone(&reported),
            run: Box::new(run),
        };
        let action = match state.live_source.as_mut() {
            None => {
                *dropped_pending = state.pending_source.take();
                state.live_source = Some(LiveSource {
                    id,
                    scope,
                    phase: SourcePhase::Starting {
                        started_at: now,
                        timed_out: false,
                    },
                    reported: Arc::clone(&reported),
                    thread: None,
                });
                FeedAction::Spawn {
                    pending,
                    reported,
                    wait: sync_wait,
                }
            }
            Some(live) => {
                let old_id = live.id;
                *dropped_pending = state.pending_source.replace(pending);
                match std::mem::replace(&mut live.phase, SourcePhase::Stopping) {
                    SourcePhase::Running(stop) | SourcePhase::Backoff(stop) => {
                        FeedAction::StopAndJoin {
                            old_id,
                            stop,
                            thread: live.thread.take(),
                            new_id: id,
                            reported,
                            wait: sync_wait,
                        }
                    }
                    SourcePhase::Starting {
                        started_at,
                        mut timed_out,
                    } => {
                        let left = sync_wait
                            .map(|limit| limit.saturating_sub(started_at.elapsed()))
                            .unwrap_or(Duration::ZERO);
                        let stalled = timed_out || (sync_wait.is_some() && left.is_zero());
                        if stalled && sync_wait.is_some() {
                            timed_out = true;
                        }
                        live.phase = SourcePhase::Starting {
                            started_at,
                            timed_out,
                        };
                        if sync_wait.is_none() || stalled {
                            FeedAction::Return(false)
                        } else {
                            FeedAction::Wait {
                                id,
                                reported,
                                deadline: now + left,
                            }
                        }
                    }
                    SourcePhase::Stopping => {
                        live.phase = SourcePhase::Stopping;
                        match sync_wait {
                            Some(limit) if !limit.is_zero() => FeedAction::Wait {
                                id,
                                reported,
                                deadline: now + limit,
                            },
                            _ => FeedAction::Return(false),
                        }
                    }
                }
            }
        };
        // Synchronous transitions that enter `wait_for_source` keep `connected`
        // across a successful scope switch so `epoch` does not advance on a
        // spurious disconnect; failure and timeout paths clear it. Non-blocking
        // transitions and immediate `Return` actions never enter
        // `wait_for_source`, so clear `connected` now before returning.
        let disconnect = match &action {
            FeedAction::Return(_) => true,
            FeedAction::Spawn { wait, .. } | FeedAction::StopAndJoin { wait, .. } => wait.is_none(),
            FeedAction::Wait { .. } => false,
        };
        if disconnect {
            self.set_connected(state, false);
        }
        action
    }

    fn set_connected(&self, state: &mut State, connected: bool) {
        if state.view.connected != connected {
            state.apply(if connected {
                Event::Connected
            } else {
                Event::Disconnected
            });
            self.notify();
        }
    }

    /// Publish a native notice unless it repeats what is known. An open needs
    /// the window's visible bounds. A move without them is always news.
    ///
    /// While a native source managed by [`Self::feed`] is active, external
    /// [`Event::Connected`] and [`Event::Disconnected`] notices are ignored so
    /// the `Running => connected` invariant remains owned by `DesktopState`.
    pub fn notice(&self, event: Event, bounds: Option<Bounds>) {
        let mut state = self.lock();
        if matches!(event, Event::Connected | Event::Disconnected) && state.source != 0 {
            return;
        }
        if state.filter.admits(event, bounds) {
            state.apply(event);
            drop(state);
            self.notify();
        }
    }

    /// Replace what the subscription knows with the windows open right now.
    pub fn seed(&self, windows: impl IntoIterator<Item = (Window, Option<Bounds>)>) {
        let mut filter = Filter::default();
        for (window, bounds) in windows {
            filter.adopt(window, bounds);
        }
        let mut state = self.lock();
        (state.filter, state.listed) = (filter, None);
    }

    /// Keep a full list of the normal windows on screen, read while the view
    /// was at `windows_epoch`.
    pub fn list(&self, windows_epoch: u64, windows: impl IntoIterator<Item = u64>) {
        let mut state = self.lock();
        if state.view.connected && state.view.windows_epoch == windows_epoch {
            state.listed = Some(windows.into_iter().collect());
        }
    }

    /// That list, while the view still is at `windows_epoch`.
    pub fn listed(&self, windows_epoch: u64) -> Option<HashSet<u64>> {
        let state = self.lock();
        let listed = state.listed.as_ref();
        listed
            .filter(|_| state.view.connected && state.view.windows_epoch == windows_epoch)
            .cloned()
    }

    /// Merge newly observed windows into the existing filter without dropping
    /// already-adopted windows or muted menu entries, and clear any cached
    /// on-screen window list so the next check re-reads it. Windows already
    /// present remain open and receive updated bounds when supplied.
    pub fn merge_seed(&self, windows: impl IntoIterator<Item = (Window, Option<Bounds>)>) {
        let mut state = self.lock();
        for (window, bounds) in windows {
            if window.id == 0 {
                continue;
            }
            state.filter.adopt(window, bounds);
            if let Some(bounds) = bounds {
                if let Some(seen) = state.filter.windows.get_mut(&window.id) {
                    seen.bounds = Some(bounds);
                }
            }
        }
        state.listed = None;
    }

    /// A window the caller already works with opens no more.
    pub fn adopt(&self, window: Window, bounds: Option<Bounds>) {
        self.lock().filter.adopt(window, bounds);
    }

    /// Like [`Self::adopt`], computing `bounds` outside the lock only when no
    /// bounds are recorded for `id` yet (since `Filter::adopt` preserves any
    /// existing `seen.bounds`).
    pub fn adopt_with(&self, window: Window, fetch_bounds: impl FnOnce() -> Option<Bounds>) {
        if window.id == 0 {
            return;
        }
        {
            let mut state = self.lock();
            if let Some(seen) = state.filter.windows.get_mut(&window.id) {
                if seen.bounds.is_some() {
                    (seen.open, seen.passive, seen.pid) = (true, false, window.pid);
                    return;
                }
            }
        }
        let bounds = fetch_bounds();
        self.adopt(window, bounds);
    }

    pub fn is_open(&self, id: u64) -> bool {
        let state = self.lock();
        state.filter.windows.get(&id).is_some_and(|w| w.open)
    }

    /// The windows of `pid` a close notice that names no window may refer
    /// to: those the subscription knows to be open, the window an active loan
    /// guards and the focused window, even when no notice announced them.
    /// Windows of other processes are never listed.
    pub fn open_windows_for_pid(&self, pid: u32) -> OpenWindowsForPid {
        let mut known = OpenWindowsForPid::default();
        if pid == 0 {
            return known;
        }
        let state = self.lock();
        let filtered = state.filter.windows.iter();
        let open = filtered.filter(|(&id, w)| id != 0 && w.open && w.pid == pid);
        known.ids.extend(open.map(|(&id, _)| id));
        let target = state.loan.as_ref().map(Loan::target);
        if let Some(target) = target.filter(|t| t.pid == pid) {
            if target.id == 0 {
                known.unscoped_loan = true;
            } else {
                known.ids.push(target.id);
            }
        }
        if let Some(focus) = state.view.focus.filter(|f| f.pid == pid && f.id != 0) {
            known.ids.push(focus.id);
        }
        known.ids.sort_unstable();
        known.ids.dedup();
        known
    }

    /// A popup that leaves focus alone opens and closes without a word,
    /// unless it takes focus or a menu later.
    pub fn ignore_popup(&self, id: u64) {
        let mut state = self.lock();
        let seen = state.filter.windows.entry(id).or_default();
        seen.passive = id != 0 && !seen.open;
    }

    /// A hidden window may open again under the same id.
    pub fn forget(&self, id: u64) {
        self.lock().filter.forget(id);
    }

    /// Drop a menu start that opened no menu, together with its end.
    pub fn mute_menu(&self, id: u64, child: i32) {
        let muted = &mut self.lock().filter.muted;
        if muted.len() == MAX_MUTED_MENUS {
            muted.pop_front();
        }
        muted.push_back((id, child));
    }

    /// Whether this menu end belongs to a muted start.
    pub fn unmute_menu(&self, id: u64, child: i32) -> bool {
        let muted = &mut self.lock().filter.muted;
        let at = muted.iter().rposition(|&menu| menu == (id, child));
        at.and_then(|at| muted.remove(at)).is_some()
    }
}

/// What [`DesktopState::open_windows_for_pid`] knows about one process.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OpenWindowsForPid {
    /// Distinct non-zero window ids, ascending.
    pub ids: Vec<u64>,
    /// An active loan guards a window of this process whose id is unknown,
    /// so a close that names no window cannot be ruled out.
    pub unscoped_loan: bool,
}

#[derive(Default)]
struct Seen {
    /// Owner of the window. Zero until a notice or adopter names it.
    pid: u32,
    open: bool,
    /// Opened without taking focus. Its close is not news either.
    passive: bool,
    bounds: Option<Bounds>,
}

/// What the source has already reported. Toolkits repeat themselves: a text
/// reflow resends a move, an old window is announced as created, a suggestion
/// list starts a menu that never opens. Adapters translate their notices.
/// Only a fact that changed reaches the journal.
#[derive(Default)]
struct Filter {
    windows: HashMap<u64, Seen>,
    muted: VecDeque<(u64, i32)>,
}

impl Filter {
    fn adopt(&mut self, window: Window, bounds: Option<Bounds>) {
        if window.id != 0 {
            let seen = self.windows.entry(window.id).or_default();
            (seen.open, seen.passive, seen.pid) = (true, false, window.pid);
            seen.bounds = seen.bounds.or(bounds);
        }
    }

    fn admits(&mut self, event: Event, bounds: Option<Bounds>) -> bool {
        match event {
            // Hidden, cloaked and 1 px windows are toolkit helpers.
            Event::Open(w) => {
                let Some(bounds) = bounds.filter(|b| w.id != 0 && b.2 >= 2 && b.3 >= 2) else {
                    return false;
                };
                let seen = self.windows.entry(w.id).or_default();
                (seen.passive, seen.pid) = (false, w.pid);
                let news = !std::mem::replace(&mut seen.open, true);
                if news {
                    seen.bounds = Some(bounds);
                }
                news
            }
            Event::Configure(w) => bounds.is_none_or(|now| {
                let seen = self.windows.entry(w.id).or_default();
                seen.bounds.replace(now) != Some(now)
            }),
            Event::Close(w) => !self.forget(w.id).is_some_and(|seen| seen.passive),
            // A modal window is created with this notice alone. Focus does
            // not prove an open: it can precede the window's own creation
            // notice, which must then still be news.
            Event::Modal(w) if w.id != 0 => {
                let seen = self.windows.entry(w.id).or_default();
                (seen.open, seen.passive, seen.pid) = (true, false, w.pid);
                true
            }
            Event::Focus(w) | Event::Modal(w) | Event::Menu(w, _) => {
                if let Some(seen) = self.windows.get_mut(&w.id) {
                    seen.passive = false;
                }
                true
            }
            _ => true,
        }
    }

    fn forget(&mut self, id: u64) -> Option<Seen> {
        self.muted.retain(|&(window, _)| window != id);
        self.windows.remove(&id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop_state::UndoWatch;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::mpsc;

    /// Poll a fact that holds from the `holds_at`th read on, publishing
    /// `events` during the first read. Answers the reads taken and the time.
    fn polled(
        limit: Duration,
        poll: Duration,
        holds_at: usize,
        events: &[Event],
    ) -> (bool, usize, Duration) {
        let desktop = DesktopState::default();
        let (started, mut reads) = (Instant::now(), 0);
        let held = desktop.poll(started + limit, poll, || {
            reads += 1;
            if reads == 1 {
                events.iter().for_each(|event| desktop.publish(*event));
            }
            (reads >= holds_at).then_some(())
        });
        (held.is_some(), reads, started.elapsed())
    }

    #[test]
    fn a_poll_reads_again_on_a_structural_change_and_at_every_interval() {
        let ms = Duration::from_millis;
        let closed = Event::Menu(Window { pid: 42, id: 7 }, false);
        // An answer already there is taken even past the deadline.
        assert_eq!(polled(ms(0), ms(5000), 1, &[]).1, 1);
        // A change that races the read is not slept through.
        let (held, reads, took) = polled(ms(5000), ms(5000), 2, &[closed]);
        assert!(held && reads == 2 && took < ms(2000), "{took:?}");
        // A paint or cursor notice is no structural change.
        let quiet = [Event::Paint(7), Event::Cursor];
        let (held, reads, took) = polled(ms(2000), ms(20), 3, &quiet);
        assert!(held && reads == 3 && took >= ms(40), "{took:?}");
        let (held, reads, _) = polled(ms(25), ms(10), usize::MAX, &[]);
        assert!(!held && reads >= 2);
        assert_eq!(polled(ms(0), ms(5000), usize::MAX, &[]).1, 1);
        // The last read is at the deadline, also between two intervals.
        let desktop = DesktopState::default();
        let end = Instant::now() + ms(25);
        let expired = || (Instant::now() >= end).then_some(());
        assert!(desktop.poll(end, ms(10), expired).is_some());
    }

    #[tokio::test]
    async fn a_wait_for_windows_wakes_on_a_window_or_focus_change_but_not_before_the_floor() {
        let ms = Duration::from_millis;
        let window = Window { pid: 42, id: 7 };
        let waited = |connected: bool, event: Option<Event>, limit, floor| async move {
            let desktop = DesktopState::default();
            desktop.set_connected(&mut desktop.lock(), connected);
            let before = desktop.snapshot();
            event.into_iter().for_each(|event| desktop.publish(event));
            let started = Instant::now();
            desktop.windows_changed_since(before, limit, floor).await;
            started.elapsed()
        };
        let took = waited(true, Some(Event::Open(window)), ms(5000), ms(30)).await;
        assert!(took >= ms(30) && took < ms(2000), "{took:?}");
        // A paint is neither, and nothing wakes a wait without a watcher.
        let took = waited(true, Some(Event::Paint(7)), ms(40), ms(1)).await;
        assert!(took >= ms(40), "{took:?}");
        let took = waited(false, Some(Event::Open(window)), ms(40), ms(1)).await;
        assert!(took >= ms(40), "{took:?}");
    }

    #[test]
    fn a_poll_wakes_on_a_change_from_another_thread() {
        let desktop = Arc::new(DesktopState::default());
        let closed = Arc::new(AtomicBool::new(false));
        let (notifier, menu) = (desktop.clone(), closed.clone());
        let started = Instant::now();
        let thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            menu.store(true, Ordering::Release);
            notifier.publish(Event::Menu(Window { pid: 42, id: 7 }, false));
        });
        let poll = Duration::from_secs(5);
        let held = desktop.poll(started + poll, poll, || {
            closed.load(Ordering::Acquire).then_some(())
        });
        thread.join().unwrap();
        assert!(held.is_some() && started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn an_awaited_fact_is_read_on_a_notice_and_never_on_a_stale_one() {
        let hour = Duration::from_secs(3600);
        let desktop = Arc::new(DesktopState::default());
        desktop.publish(Event::Connected);
        // Known before the wait began: no reason to read twice.
        desktop.publish(Event::WindowList);
        let (reads, read) = std::sync::mpsc::channel();
        let restored = Arc::new(AtomicBool::new(false));
        let waiting = {
            let (desktop, restored) = (desktop.clone(), restored.clone());
            thread::spawn(move || {
                desktop.await_fact(Instant::now() + hour, Duration::ZERO, hour, || {
                    let seen = restored.load(Ordering::Acquire);
                    reads.send(seen).unwrap();
                    seen.then_some(())
                })
            })
        };
        let next = || read.recv_timeout(Duration::from_secs(10));
        assert_eq!(next(), Ok(false));
        // Neither the older notices nor a repaint ask for another read.
        desktop.publish(Event::Paint(7));
        assert!(read.recv_timeout(Duration::from_millis(50)).is_err());
        restored.store(true, Ordering::Release);
        desktop.publish(Event::Configure(Window { pid: 42, id: 7 }));
        assert_eq!(next(), Ok(true));
        assert_eq!(waiting.join().unwrap(), Some(()));
    }

    #[test]
    fn an_awaited_fact_falls_back_to_the_tick_of_its_feed_and_to_the_deadline() {
        let hour = Duration::from_secs(3600);
        let soon = Duration::from_millis(1);
        for connected in [false, true] {
            let desktop = DesktopState::default();
            desktop.set_connected(&mut desktop.lock(), connected);
            let (unfed, missed) = if connected {
                (hour, soon)
            } else {
                (soon, hour)
            };
            let third = |mut reads: u32| {
                move || {
                    reads += 1;
                    (reads == 3).then_some(reads)
                }
            };
            let end = Instant::now() + hour;
            assert_eq!(desktop.await_fact(end, unfed, missed, third(0)), Some(3));
            // The last read is made at the deadline, not before it.
            let end = Instant::now() + Duration::from_millis(20);
            let late = || (Instant::now() >= end).then_some(());
            assert_eq!(desktop.await_fact(end, hour, hour, late), Some(()));
        }
    }

    #[test]
    fn notices_do_not_enter_isolation_and_a_handoff_retires_watches_once() {
        let desktop: &'static DesktopState = Box::leak(Box::default());
        desktop.publish(Event::Connected);
        assert!(!desktop.is_isolated());
        desktop.note_activation();
        assert_eq!(desktop.era(), 0);

        let watch = UndoWatch::arm_on(|| desktop);
        assert!(watch.is_armed());
        assert!(desktop.is_isolated());
        desktop.end_era(true);
        assert!(!watch.is_armed());
        assert!(!desktop.is_isolated());
        desktop.end_era(true);
        desktop.note_activation();
        assert_eq!(desktop.era(), 2, "the next era");
    }

    #[test]
    fn a_gesture_restores_only_its_own_activation() {
        let target = Window { pid: 42, id: 1 };
        let previous = Window { pid: 7, id: 3 };
        assert!(target.can_restore(previous, target));
        for now in [
            Window::default(),
            previous,
            Window { pid: 42, id: 2 },
            Window { pid: 7, id: 1 },
        ] {
            assert!(!target.can_restore(previous, now));
        }
        assert!(!target.can_restore(target, target));
        assert!(!target.can_restore(Window::default(), target));
    }

    #[tokio::test]
    async fn a_read_cannot_redirect_the_feeder_while_activation_is_starting() {
        let state = DesktopState::default();
        state.install(|_| panic!("changed an active subscription"));
        let _call = crate::tool::DesktopCall::acquire().await.unwrap();
        state.observe_target(Window { id: 3, pid: 4 });
    }

    #[test]
    fn only_a_new_paint_of_this_surface_or_an_owned_change_prompts_readback() {
        let state = DesktopState::default();
        let target = Window { id: 8, pid: 2 };
        state.publish(Event::Paint(8));
        let before = state.snapshot();
        let reaction = || state.reaction_since(before, target, Instant::now());
        assert!(!reaction());
        state.publish(Event::Cursor);
        state.publish(Event::Paint(9));
        state.publish(Event::Open(Window { id: 9, pid: 3 }));
        assert!(!reaction());
        state.publish(Event::Paint(8));
        assert!(reaction());
        let before = state.snapshot();
        state.publish(Event::Modal(Window { id: 10, pid: 2 }));
        assert!(state.reaction_since(before, target, Instant::now()));
    }

    #[tokio::test]
    async fn a_structural_wait_ignores_damage_and_observes_disconnect() {
        let state = DesktopState::default();
        state.publish(Event::Connected);
        let mut seen = state.snapshot();
        state.publish(Event::Paint(7));
        state.publish(Event::Cursor);
        {
            let wait = state.structure_changed(&mut seen, Duration::ZERO);
            tokio::pin!(wait);
            tokio::select! {
                biased;
                _ = &mut wait => panic!("paint or fallback woke a connected watch"),
                _ = tokio::task::yield_now() => {}
            }
            state.publish(Event::Disconnected);
            wait.await;
        }
        assert!(!seen.connected && !state.snapshot().connected);
        state.structure_changed(&mut seen, Duration::ZERO).await;
    }

    #[tokio::test]
    async fn a_follower_that_fell_behind_catches_up_with_the_latest_view() {
        let state = DesktopState::default();
        let mut seen = state.snapshot();
        let focus = Event::Focus(Window { id: 1, pid: 2 });
        for event in [focus, Event::Cursor, Event::Paint(1)] {
            state.publish(event);
        }
        for _ in 0..=JOURNAL {
            state.publish(focus);
        }
        state.structure_changed(&mut seen, Duration::MAX).await;
        assert_eq!(seen, state.snapshot());
        assert_eq!((seen.paint, seen.focus_epoch), (Some((1, 3)), 130));
        assert_eq!(state.lock().changes.len(), JOURNAL);
        state.publish(Event::Disconnected);
        state.structure_changed(&mut seen, Duration::MAX).await;
        assert!(seen.focus.is_none() && seen.paint.is_none());
    }

    #[test]
    fn a_destroy_without_a_pid_still_retires_the_matching_hints() {
        let state = DesktopState::default();
        let held = Window { id: 8, pid: 2 };
        state.publish(Event::Focus(held));
        state.publish(Event::Menu(held, true));
        state.publish(Event::Paint(held.id));
        let before = state.snapshot();
        state.publish(Event::Close(Window { id: 7, pid: 0 }));
        assert_eq!(state.snapshot().focus, Some(held));
        assert_eq!(state.snapshot().menu, Some(held));
        state.publish(Event::Close(Window { id: 8, pid: 0 }));
        let after = state.snapshot();
        assert!(after.focus.is_none() && after.menu.is_none() && after.paint.is_none());
        assert!(after.focus_epoch > before.focus_epoch);
    }

    #[test]
    fn a_late_close_cannot_erase_a_different_owner_of_the_same_id() {
        let state = DesktopState::default();
        let old = Window { id: 8, pid: 2 };
        let new = Window { id: 8, pid: 3 };
        state.publish(Event::Menu(old, true));
        state.publish(Event::Menu(new, true));
        state.publish(Event::Focus(new));
        state.publish(Event::Menu(old, false));
        state.publish(Event::Close(old));
        assert_eq!(state.snapshot().menu, Some(new));
        assert_eq!(state.snapshot().focus, Some(new));
        state.publish(Event::Menu(Window { id: 0, ..new }, false));
        state.publish(Event::Focus(Window::default()));
        assert!(state.snapshot().menu.is_none() && state.snapshot().focus.is_none());
    }

    #[tokio::test]
    async fn recycled_ids_do_not_route_frames_between_streams() {
        let (a, mut first) = desktop().surface(27);
        let (_b, second) = desktop().surface(27);
        a.publish();
        first.changed().await.unwrap();
        assert!(!second.has_changed().unwrap());
        drop(first);
        a.closed().await;
    }

    const RECT: Option<Bounds> = Some((84, 31, 940, 680));

    fn window(id: u64) -> Window {
        Window { pid: 1, id }
    }

    #[test]
    fn only_new_visible_windows_and_real_moves_are_news() {
        let mut filter = Filter::default();
        filter.adopt(window(100), RECT);
        filter.adopt(window(0), RECT);
        let moved = Some((120, 31, 940, 680));
        for (event, bounds, news) in [
            // A text reflow resends the geometry of a window that stayed put.
            (Event::Configure(window(100)), RECT, false),
            (Event::Configure(window(100)), moved, true),
            (Event::Configure(window(100)), moved, false),
            (Event::Configure(window(100)), None, true),
            // An open window announced late, then helpers nobody can see.
            (Event::Open(window(100)), moved, false),
            (Event::Open(window(0)), RECT, false),
            (Event::Open(window(201)), None, false),
            (Event::Open(window(202)), Some((0, 0, 1, 1)), false),
            // Created and then shown. After it closes, the id is new again.
            (Event::Open(window(203)), RECT, true),
            (Event::Open(window(203)), RECT, false),
            (Event::Close(window(203)), None, true),
            (Event::Open(window(203)), RECT, true),
            (Event::Close(window(0)), None, true),
        ] {
            assert_eq!(filter.admits(event, bounds), news, "{event:?} {bounds:?}");
        }
        filter.forget(203);
        assert!(filter.admits(Event::Open(window(203)), RECT));
    }

    #[test]
    fn a_passive_popup_closes_quietly_unless_it_became_active() {
        let machine = DesktopState::default();
        let news = |event| machine.lock().filter.admits(event, RECT);
        machine.ignore_popup(501);
        assert!(!news(Event::Close(window(501))));
        assert!(news(Event::Close(window(501))), "dropped once");
        // An open window never turns passive, and a refused open changes nothing.
        assert!(news(Event::Open(window(502))));
        machine.ignore_popup(502);
        assert!(news(Event::Close(window(502))));
        machine.ignore_popup(503);
        assert!(!machine.lock().filter.admits(Event::Open(window(503)), None));
        assert!(news(Event::Configure(window(503))));
        assert!(!news(Event::Close(window(503))));
        for activity in [
            Event::Open(window(504)),
            Event::Focus(window(504)),
            Event::Modal(window(504)),
            Event::Menu(window(504), true),
            Event::Menu(window(504), false),
        ] {
            machine.ignore_popup(504);
            assert!(!machine.is_open(504));
            assert!(news(activity));
            assert!(news(Event::Close(window(504))), "{activity:?}");
        }
        machine.ignore_popup(505);
        machine.seed([]);
        assert!(news(Event::Close(window(505))));
    }

    #[test]
    fn adopt_with_skips_fetch_when_bounds_already_known_and_clears_passive() {
        let machine = DesktopState::default();
        machine.seed([(window(10), RECT)]);
        // Mark the already-bounded entry passive as can happen before adoption.
        machine.lock().filter.windows.get_mut(&10).unwrap().passive = true;
        machine.lock().filter.windows.get_mut(&10).unwrap().open = false;

        let calls = AtomicUsize::new(0);
        machine.adopt_with(window(10), || {
            calls.fetch_add(1, Ordering::Relaxed);
            Some((99, 99, 99, 99))
        });
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(machine.is_open(10));
        {
            let state = machine.lock();
            let seen = &state.filter.windows[&10];
            assert!(!seen.passive);
            assert_eq!(seen.bounds, RECT);
        }

        // Clearing passive means a subsequent Close is admitted as news.
        assert!(machine.lock().filter.admits(Event::Close(window(10)), None));
    }

    #[test]
    fn adopt_with_fetches_when_missing_or_bounds_none_or_after_forget() {
        let machine = DesktopState::default();
        let calls = AtomicUsize::new(0);

        // Absent id fetches bounds once.
        machine.adopt_with(window(20), || {
            calls.fetch_add(1, Ordering::Relaxed);
            None
        });
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(machine.is_open(20));

        // Previously adopted with `None` bounds still fetches until populated.
        machine.adopt_with(window(20), || {
            calls.fetch_add(1, Ordering::Relaxed);
            RECT
        });
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(machine.lock().filter.windows[&20].bounds, RECT);

        // Once bounds are present, subsequent adopt_with skips the fetch.
        machine.adopt_with(window(20), || panic!("bounds already populated"));

        // After forget, adopt_with fetches again.
        machine.forget(20);
        let moved = Some((1, 2, 300, 400));
        machine.adopt_with(window(20), || {
            calls.fetch_add(1, Ordering::Relaxed);
            moved
        });
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        assert_eq!(machine.lock().filter.windows[&20].bounds, moved);
    }

    #[test]
    fn adopt_with_ignores_zero_id_without_fetching() {
        let machine = DesktopState::default();
        machine.adopt_with(window(0), || {
            panic!("zero window id must not invoke fetch_bounds")
        });
        assert!(!machine.is_open(0));
    }

    #[test]
    fn muted_menus_pair_their_ends_and_stay_bounded() {
        let desktop = DesktopState::default();
        desktop.mute_menu(100, -9);
        desktop.mute_menu(100, -9);
        assert!(desktop.unmute_menu(100, -9) && desktop.unmute_menu(100, -9));
        assert!(!desktop.unmute_menu(100, -9));
        desktop.mute_menu(100, -11);
        desktop.mute_menu(200, -11);
        desktop.forget(100);
        assert!(!desktop.unmute_menu(100, -11) && desktop.unmute_menu(200, -11));
        for child in 0..=MAX_MUTED_MENUS as i32 {
            desktop.mute_menu(300, child);
        }
        assert!(!desktop.unmute_menu(300, 0));
        assert!(desktop.unmute_menu(300, MAX_MUTED_MENUS as i32));
    }

    #[test]
    fn one_source_runs_per_scope_and_its_end_disconnects() {
        let machine: &'static DesktopState = Box::leak(Box::default());
        let wait = Duration::from_secs(5);
        let source = |ready: Ready| {
            let (stop, stopped) = mpsc::channel::<()>();
            if ready.up(true, move || drop(stop)) {
                let _ = stopped.recv();
            }
        };
        assert!(machine.feed("one", 1, wait, source));
        assert!(machine.feed("same", 1, wait, |_| panic!("already running")));
        let first = machine.snapshot();
        // Moving to another process stops the first source. Its end is not
        // the desktop's.
        assert!(machine.feed("two", 2, wait, source));
        assert_eq!(machine.snapshot().epoch, first.epoch);
        // A source that cannot subscribe leaves the desktop unsubscribed, and
        // the next watch tries again.
        assert!(!machine.feed("broken", 3, wait, |_| {}));
        assert!(!machine.snapshot().connected);
        assert!(machine.feed("again", 3, wait, |ready| {
            ready.up(true, || {});
        }));
        let ended = || machine.until(Instant::now() + wait, |s| (!s.connected).then_some(()));
        assert!(ended().is_some(), "its thread returned");
    }

    #[test]
    fn switching_scopes_joins_previous_source_before_spawning_next() {
        let machine: &'static DesktopState = Box::leak(Box::default());
        let wait = Duration::from_secs(5);
        let current = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));
        let teardowns = Arc::new(AtomicUsize::new(0));

        let mut initial_epoch = None;
        for scope in 1..=50u32 {
            let current_ref = Arc::clone(&current);
            let max_ref = Arc::clone(&max_concurrent);
            let teardowns_ref = Arc::clone(&teardowns);
            assert!(machine.feed("switch", scope, wait, move |ready| {
                let active = current_ref.fetch_add(1, Ordering::AcqRel) + 1;
                max_ref.fetch_max(active, Ordering::AcqRel);
                let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
                if ready.up(true, move || {
                    let _ = stop_tx.try_send(());
                }) {
                    let _ = stop_rx.recv();
                }
                thread::yield_now();
                teardowns_ref.fetch_add(1, Ordering::AcqRel);
                current_ref.fetch_sub(1, Ordering::AcqRel);
            }));
            let epoch = machine.snapshot().epoch;
            if let Some(expected) = initial_epoch {
                assert_eq!(epoch, expected, "scope switch must not emit disconnect");
            } else {
                initial_epoch = Some(epoch);
            }
            assert_eq!(
                teardowns.load(Ordering::Acquire),
                (scope - 1) as usize,
                "previous source must finish teardown before next source starts"
            );
        }

        // Stop the final active source cleanly.
        assert!(!machine.feed("stop", 999, wait, |_| {}));
        assert_eq!(max_concurrent.load(Ordering::Acquire), 1);
        assert_eq!(current.load(Ordering::Acquire), 0);
        assert_eq!(teardowns.load(Ordering::Acquire), 50);
    }

    #[test]
    fn timeout_tracks_draining_thread_and_prevents_overlap() {
        let machine: &'static DesktopState = Box::leak(Box::default());
        let current = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));
        let late_ready_accepted = Arc::new(AtomicBool::new(true));
        let next_started = Arc::new(AtomicBool::new(false));
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);

        let c1 = Arc::clone(&current);
        let m1 = Arc::clone(&max_concurrent);
        let late = Arc::clone(&late_ready_accepted);
        let first = machine.feed("slow", 1, Duration::from_millis(25), move |ready| {
            let active = c1.fetch_add(1, Ordering::AcqRel) + 1;
            m1.fetch_max(active, Ordering::AcqRel);
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            let accepted = ready.up(true, || {});
            late.store(accepted, Ordering::Release);
            c1.fetch_sub(1, Ordering::AcqRel);
        });
        assert!(!first);
        assert!(!machine.snapshot().connected);
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("slow source started");

        let c2 = Arc::clone(&current);
        let m2 = Arc::clone(&max_concurrent);
        let ns = Arc::clone(&next_started);
        let (next_done_tx, next_done_rx) = mpsc::sync_channel::<()>(1);
        let switch_started = Instant::now();
        // Switching while a prior setup thread has no `stop` callback must not
        // block on `.join()`; it advances the generation and queues `next`.
        let switched = machine.feed("next", 2, Duration::from_secs(5), move |ready| {
            ns.store(true, Ordering::Release);
            let active = c2.fetch_add(1, Ordering::AcqRel) + 1;
            m2.fetch_max(active, Ordering::AcqRel);
            let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
            if ready.up(true, move || {
                let _ = stop_tx.try_send(());
            }) {
                let _ = next_done_tx.try_send(());
                let _ = stop_rx.recv();
            }
            c2.fetch_sub(1, Ordering::AcqRel);
        });
        assert!(!switched);
        assert!(
            switch_started.elapsed() < Duration::from_millis(500),
            "feed must not block on a stalled prior setup thread: {:?}",
            switch_started.elapsed()
        );
        assert!(
            !next_started.load(Ordering::Acquire),
            "next source must wait until the draining thread exits"
        );

        release_tx.send(()).unwrap();
        next_done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("queued replacement source must start once stalled thread exits");
        assert!(machine.snapshot().connected);
        assert!(next_started.load(Ordering::Acquire));
        assert!(
            !late_ready_accepted.load(Ordering::Acquire),
            "late Ready::up after supersession must return false"
        );
        assert_eq!(max_concurrent.load(Ordering::Acquire), 1);

        // Drain the installed replacement cleanly.
        assert!(!machine.feed("stop", 999, Duration::from_secs(2), |_| {}));
    }

    #[test]
    fn stalled_same_scope_self_installs_without_blocking_or_duplicate_spawn() {
        let machine: &'static DesktopState = Box::leak(Box::default());
        let spawns = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);

        let s1 = Arc::clone(&spawns);
        assert!(
            !machine.feed("slow", 7, Duration::from_millis(20), move |ready| {
                s1.fetch_add(1, Ordering::AcqRel);
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
                if ready.up(true, move || {
                    let _ = stop_tx.try_send(());
                }) {
                    let _ = stop_rx.recv();
                }
            })
        );
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first setup thread entered");

        // Re-requesting the same scope while stalled returns immediately without
        // joining or spawning a duplicate thread.
        let retry_started = Instant::now();
        let s2 = Arc::clone(&spawns);
        assert!(!machine.feed("dup", 7, Duration::from_secs(5), move |_| {
            s2.fetch_add(1, Ordering::AcqRel);
        }));
        assert!(retry_started.elapsed() < Duration::from_millis(500));
        assert_eq!(spawns.load(Ordering::Acquire), 1);
        assert!(!machine.snapshot().connected);

        // Once unblocked, the original generation is still current and self-installs.
        release_tx.send(()).unwrap();
        assert!(machine
            .until(Instant::now() + Duration::from_secs(2), |s| s
                .connected
                .then_some(()))
            .is_some());
        assert_eq!(spawns.load(Ordering::Acquire), 1);

        // Subsequent same-scope call returns true immediately without spawning.
        assert!(machine.feed("already-up", 7, Duration::from_secs(5), |_| {
            panic!("already connected for scope 7");
        }));
        assert!(!machine.feed("stop", 999, Duration::from_secs(2), |_| {}));
    }

    #[test]
    fn queued_replacements_coalesce_while_prior_setup_is_stalled() {
        let machine: &'static DesktopState = Box::leak(Box::default());
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let ran = Arc::new(Mutex::new(Vec::<u32>::new()));

        assert!(
            !machine.feed("s1", 1, Duration::from_millis(20), move |ready| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                assert!(!ready.up(true, || {}), "stale generation must be rejected");
            })
        );
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let r2 = Arc::clone(&ran);
        assert!(!machine.feed("s2", 2, Duration::from_secs(5), move |_| {
            r2.lock().unwrap().push(2);
        }));
        let r3 = Arc::clone(&ran);
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
        assert!(
            !machine.feed("s3", 3, Duration::from_secs(5), move |ready| {
                r3.lock().unwrap().push(3);
                let _ = ready.up(true, || {});
                let _ = done_tx.try_send(());
            })
        );
        // Repeating the already-queued scope keeps the single pending slot.
        assert!(!machine.feed("s3-dup", 3, Duration::from_secs(5), |_| {
            panic!("duplicate queued scope must not replace pending source");
        }));

        release_tx.send(()).unwrap();
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(*ran.lock().unwrap(), vec![3]);
    }

    #[test]
    fn observe_target_runs_non_blockingly_and_coalesces_on_single_worker() {
        struct Harness {
            machine: &'static DesktopState,
            seen_tx: mpsc::SyncSender<Window>,
            release_rx: Mutex<Option<mpsc::Receiver<()>>>,
            feed_done_tx: mpsc::SyncSender<Window>,
            in_flight: AtomicUsize,
            max_in_flight: AtomicUsize,
        }
        static HARNESS: OnceLock<Harness> = OnceLock::new();

        fn feeder(target: Window) {
            let h = HARNESS.get().unwrap();
            let active = h.in_flight.fetch_add(1, Ordering::AcqRel) + 1;
            h.max_in_flight.fetch_max(active, Ordering::AcqRel);
            let _ = h.seen_tx.send(target);
            if target.pid == 10 {
                if let Some(rx) = h.release_rx.lock().unwrap().take() {
                    let _ = rx.recv_timeout(Duration::from_secs(2));
                }
            } else {
                // Even with a long `wait`, calls from `observe_target` must not block waiting.
                let _ = h
                    .machine
                    .feed("obs", target.pid, Duration::from_secs(5), |ready| {
                        let _ = ready.up(true, || {});
                    });
            }
            let _ = h.feed_done_tx.send(target);
            h.in_flight.fetch_sub(1, Ordering::AcqRel);
        }

        let machine: &'static DesktopState = Box::leak(Box::default());
        let (seen_tx, seen_rx) = mpsc::sync_channel::<Window>(8);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let (feed_done_tx, feed_done_rx) = mpsc::sync_channel::<Window>(8);
        assert!(HARNESS
            .set(Harness {
                machine,
                seen_tx,
                release_rx: Mutex::new(Some(release_rx)),
                feed_done_tx,
                in_flight: AtomicUsize::new(0),
                max_in_flight: AtomicUsize::new(0),
            })
            .is_ok());

        // Exercise the dispatcher loop directly without racing other tests'
        // global `DesktopCall::acquire()` lane lock (lease refusal is verified
        // in `a_read_cannot_redirect_the_feeder_while_activation_is_starting`).
        let dispatcher = Arc::clone(&machine.observe);
        let enqueue = |target: Window| {
            if dispatcher.record_pending(feeder, target) {
                let d = Arc::clone(&dispatcher);
                thread::spawn(move || d.run_loop_with(|| true));
            }
        };
        let started = Instant::now();
        enqueue(Window { pid: 10, id: 1 });
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "observe_target must return without waiting for feeder"
        );
        assert_eq!(
            seen_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            Window { pid: 10, id: 1 }
        );

        // While the single worker is busy on pid 10, burst calls coalesce to the latest target.
        enqueue(Window { pid: 11, id: 2 });
        enqueue(Window { pid: 12, id: 3 });
        release_tx.send(()).unwrap();

        assert_eq!(
            feed_done_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            Window { pid: 10, id: 1 }
        );
        assert_eq!(
            seen_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            Window { pid: 12, id: 3 }
        );
        assert_eq!(
            feed_done_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            Window { pid: 12, id: 3 }
        );
        assert_eq!(
            HARNESS.get().unwrap().max_in_flight.load(Ordering::Acquire),
            1
        );
    }

    #[test]
    fn watch_cancels_stale_pending_observe_target() {
        static CALLS: OnceLock<Mutex<Vec<u32>>> = OnceLock::new();
        static RELEASE: OnceLock<Mutex<Option<mpsc::Receiver<()>>>> = OnceLock::new();
        static ENTERED: OnceLock<mpsc::SyncSender<()>> = OnceLock::new();

        fn feeder(target: Window) {
            if target.pid == 20 {
                let _ = ENTERED.get().unwrap().try_send(());
                if let Some(rx) = RELEASE.get().unwrap().lock().unwrap().take() {
                    let _ = rx.recv_timeout(Duration::from_secs(2));
                }
            }
            CALLS.get().unwrap().lock().unwrap().push(target.pid);
        }

        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let _ = CALLS.set(Mutex::new(Vec::new()));
        let _ = RELEASE.set(Mutex::new(Some(release_rx)));
        let _ = ENTERED.set(entered_tx);

        let machine: &'static DesktopState = Box::leak(Box::default());
        machine.install(feeder);
        let dispatcher = Arc::clone(&machine.observe);
        let enqueue = |target: Window| {
            if dispatcher.record_pending(feeder, target) {
                let d = Arc::clone(&dispatcher);
                thread::spawn(move || d.run_loop_with(|| true));
            }
        };
        enqueue(Window { pid: 20, id: 1 });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        // Queue pid 21 behind the busy worker, then preempt with an action watch(30).
        enqueue(Window { pid: 21, id: 2 });
        machine.watch(Window { pid: 30, id: 3 });
        release_tx.send(()).unwrap();
        // Wait for pid 20 to finish recording.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !CALLS.get().unwrap().lock().unwrap().contains(&20) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let recorded = CALLS.get().unwrap().lock().unwrap().clone();
        assert!(recorded.contains(&30));
        assert!(
            !recorded.contains(&21),
            "stale pending observe_target must be cancelled: {recorded:?}"
        );
    }

    #[test]
    fn observe_target_switch_to_stalled_replacement_disconnects() {
        struct Harness {
            machine: &'static DesktopState,
            entered_tx: mpsc::SyncSender<()>,
            release_rx: Mutex<Option<mpsc::Receiver<()>>>,
            feed_returned_tx: mpsc::SyncSender<bool>,
        }
        static HARNESS: OnceLock<Harness> = OnceLock::new();

        fn feeder(target: Window) {
            let h = HARNESS.get().unwrap();
            let result =
                h.machine
                    .feed("obs-switch", target.pid, Duration::from_secs(5), |ready| {
                        let _ = HARNESS.get().unwrap().entered_tx.try_send(());
                        if let Some(rx) = HARNESS.get().unwrap().release_rx.lock().unwrap().take() {
                            let _ = rx.recv_timeout(Duration::from_secs(2));
                        }
                        let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
                        if ready.up(true, move || {
                            let _ = stop_tx.try_send(());
                        }) {
                            let _ = stop_rx.recv();
                        }
                    });
            let _ = h.feed_returned_tx.try_send(result);
        }

        let machine: &'static DesktopState = Box::leak(Box::default());
        let wait = Duration::from_secs(5);
        assert!(machine.feed("initial", 1, wait, |ready| {
            let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
            if ready.up(true, move || {
                let _ = stop_tx.try_send(());
            }) {
                let _ = stop_rx.recv();
            }
        }));
        let before = machine.snapshot();
        assert!(before.connected);

        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let (feed_returned_tx, feed_returned_rx) = mpsc::sync_channel::<bool>(1);
        assert!(HARNESS
            .set(Harness {
                machine,
                entered_tx,
                release_rx: Mutex::new(Some(release_rx)),
                feed_returned_tx,
            })
            .is_ok());

        let dispatcher = Arc::clone(&machine.observe);
        assert!(dispatcher.record_pending(feeder, Window { pid: 2, id: 20 }));
        let worker = thread::spawn(move || dispatcher.run_loop_with(|| true));

        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("replacement source entered Starting");
        assert!(
            !feed_returned_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("non-blocking feed must return while replacement stalls"),
            "non-blocking switch to stalled replacement must report false"
        );

        let stalled = machine.snapshot();
        assert!(
            !stalled.connected,
            "connected must drop to false while replacement stalls in Starting"
        );
        assert!(stalled.epoch > before.epoch);
        let saw_disconnect = machine
            .lock()
            .changes
            .iter()
            .any(|&(epoch, _, event)| epoch > before.epoch && event == Event::Disconnected);
        assert!(saw_disconnect, "Event::Disconnected must be emitted");

        // Once the stalled replacement finishes setup, it reconnects cleanly.
        release_tx.send(()).unwrap();
        assert!(machine
            .until(Instant::now() + Duration::from_secs(2), |s| s
                .connected
                .then_some(()))
            .is_some());
        assert!(!machine.feed("stop", 999, Duration::from_secs(2), |_| {}));
        worker.join().unwrap();
    }

    #[test]
    fn pending_source_live_stalled_expiry_clears_connected() {
        let machine: &'static DesktopState = Box::leak(Box::default());
        let wait = Duration::from_secs(5);
        assert!(machine.feed("s1", 1, wait, |ready| {
            let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
            if ready.up(true, move || {
                let _ = stop_tx.try_send(());
            }) {
                let _ = stop_rx.recv();
            }
        }));
        let before = machine.snapshot();
        assert!(before.connected);

        let (s2_entered_tx, s2_entered_rx) = mpsc::sync_channel::<()>(1);
        let (s2_release_tx, s2_release_rx) = mpsc::sync_channel::<()>(1);
        let t2 = thread::spawn(move || {
            machine.feed("s2", 2, wait, move |ready| {
                let _ = s2_entered_tx.try_send(());
                let _ = s2_release_rx.recv_timeout(Duration::from_secs(5));
                let _ = ready.up(true, || {});
            })
        });
        s2_entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("s2 entered Starting");

        let t3 = thread::spawn(move || machine.feed("s3", 3, wait, |_| {}));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !machine
            .lock()
            .pending_source
            .as_ref()
            .is_some_and(|p| p.scope == 3)
        {
            assert!(Instant::now() < deadline, "s3 must be queued as pending");
            thread::sleep(Duration::from_millis(2));
        }
        assert!(machine.snapshot().connected);

        thread::sleep(Duration::from_millis(25));
        assert!(!machine.feed("s3-short", 3, Duration::from_millis(10), |_| {}));
        assert!(
            !machine.snapshot().connected,
            "expired pending_source live_stalled branch must clear connected"
        );
        let saw_disconnect = machine
            .lock()
            .changes
            .iter()
            .any(|&(epoch, _, event)| epoch > before.epoch && event == Event::Disconnected);
        assert!(saw_disconnect, "Event::Disconnected must be emitted");

        s2_release_tx.send(()).unwrap();
        let _ = t2.join().unwrap();
        let _ = t3.join().unwrap();
    }

    #[test]
    fn acquired_cancels_pending_observe_without_isolation() {
        let machine = DesktopState::default();
        assert!(!machine.is_isolated());

        {
            let mut queue = unpoisoned(machine.observe.queue.lock());
            queue.running = true;
        }
        fn noop(_: Window) {}
        assert!(!machine
            .observe
            .record_pending(noop, Window { pid: 5, id: 9 }));
        let epoch_before = machine.observe.watch_epoch.load(Ordering::Acquire);

        super::super::loan::acquired_on(None);
        super::super::loan::acquired_on(Some(&machine));
        assert!(!machine.is_isolated());
        assert!(machine.observe.watch_epoch.load(Ordering::Acquire) > epoch_before);
        assert!(unpoisoned(machine.observe.queue.lock()).pending.is_none());

        // If `acquired_on` runs right as `can_claim_lane` succeeds, `feeder` is skipped.
        let called = Arc::new(AtomicBool::new(false));
        static CALLED: OnceLock<Arc<AtomicBool>> = OnceLock::new();
        let _ = CALLED.set(Arc::clone(&called));
        fn record_call(_: Window) {
            CALLED.get().unwrap().store(true, Ordering::Release);
        }
        assert!(!machine
            .observe
            .record_pending(record_call, Window { pid: 6, id: 10 }));
        let dispatcher = Arc::clone(&machine.observe);
        let machine_ref = &machine;
        dispatcher.run_loop_with(|| {
            super::super::loan::acquired_on(Some(machine_ref));
            true
        });
        assert!(!called.load(Ordering::Acquire));
    }

    #[test]
    fn source_end_drops_running_stop_outside_state_lock() {
        struct LockCheckGuard {
            machine: &'static DesktopState,
            unlocked: Arc<AtomicBool>,
            done_tx: mpsc::SyncSender<()>,
        }
        impl Drop for LockCheckGuard {
            fn drop(&mut self) {
                let is_unlocked = self.machine.state.try_lock().is_ok();
                self.unlocked.store(is_unlocked, Ordering::Release);
                let _ = self.done_tx.try_send(());
            }
        }

        let machine: &'static DesktopState = Box::leak(Box::default());
        let unlocked = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let guard = LockCheckGuard {
            machine,
            unlocked: Arc::clone(&unlocked),
            done_tx,
        };
        assert!(
            machine.feed("self-exit", 1, Duration::from_secs(5), move |ready| {
                let _ = ready.up(true, move || {
                    let _ = &guard;
                });
                let _ = release_rx.recv_timeout(Duration::from_secs(2));
            })
        );

        release_tx.send(()).unwrap();
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("stop closure dropped when SourceEnd ran");
        assert!(
            unlocked.load(Ordering::Acquire),
            "SourceEnd::drop must drop SourcePhase::Running(stop) outside state lock"
        );
    }

    #[test]
    fn spawn_failure_clears_pending_source_without_stranding() {
        struct DropUnlocked {
            machine: &'static DesktopState,
            unlocked: Arc<AtomicBool>,
        }
        impl Drop for DropUnlocked {
            fn drop(&mut self) {
                self.unlocked
                    .store(self.machine.state.try_lock().is_ok(), Ordering::Release);
            }
        }

        let machine: &'static DesktopState = Box::leak(Box::default());
        let reported_live = Arc::new(AtomicU8::new(REPORT_PENDING));
        let reported_pending = Arc::new(AtomicU8::new(REPORT_PENDING));
        let pending_dropped_unlocked = Arc::new(AtomicBool::new(false));
        let guard = DropUnlocked {
            machine,
            unlocked: Arc::clone(&pending_dropped_unlocked),
        };
        {
            let mut state = machine.lock();
            state.sources = 2;
            state.source = 2;
            machine.set_connected(&mut state, true);
            state.live_source = Some(LiveSource {
                id: 1,
                scope: 10,
                phase: SourcePhase::Starting {
                    started_at: Instant::now(),
                    timed_out: false,
                },
                reported: Arc::clone(&reported_live),
                thread: None,
            });
            state.pending_source = Some(PendingSource {
                name: "pending".into(),
                id: 2,
                scope: 20,
                reported: Arc::clone(&reported_pending),
                run: Box::new(move |_| {
                    let _ = &guard;
                }),
            });
        }
        let before = machine.snapshot();
        assert!(before.connected);

        machine.fail_reserved_source(1, &reported_live);

        {
            let state = machine.lock();
            assert!(state.live_source.is_none());
            assert!(state.pending_source.is_none());
            assert_eq!(state.source, 0);
            assert!(!state.view.connected);
            assert!(state
                .changes
                .iter()
                .any(|&(epoch, _, event)| epoch > before.epoch && event == Event::Disconnected));
        }
        assert_eq!(reported_live.load(Ordering::Acquire), REPORT_DISCONNECTED);
        assert_eq!(
            reported_pending.load(Ordering::Acquire),
            REPORT_DISCONNECTED
        );
        assert!(
            pending_dropped_unlocked.load(Ordering::Acquire),
            "pending source must be dropped outside state lock"
        );
    }

    #[test]
    fn early_stop_before_park_does_not_leak() {
        let machine: &'static DesktopState = Box::leak(Box::default());
        let wait = Duration::from_secs(5);
        let current = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));
        let first_exited = Arc::new(AtomicBool::new(false));
        let (stopped_tx, stopped_rx) = mpsc::sync_channel::<()>(1);
        let (allow_park_tx, allow_park_rx) = mpsc::sync_channel::<()>(1);

        let c1 = Arc::clone(&current);
        let m1 = Arc::clone(&max_concurrent);
        let exited = Arc::clone(&first_exited);
        assert!(machine.feed("early", 1, wait, move |ready| {
            let active = c1.fetch_add(1, Ordering::AcqRel) + 1;
            m1.fetch_max(active, Ordering::AcqRel);
            let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
            if ready.up(true, move || {
                let _ = stop_tx.try_send(());
                let _ = stopped_tx.send(());
            }) {
                // Delay parking until the caller has already invoked `stop`.
                let _ = allow_park_rx.recv();
                let _ = stop_rx.recv();
            }
            exited.store(true, Ordering::Release);
            c1.fetch_sub(1, Ordering::AcqRel);
        }));

        let c2 = Arc::clone(&current);
        let m2 = Arc::clone(&max_concurrent);
        let switcher = thread::spawn(move || {
            machine.feed("replacement", 2, wait, move |ready| {
                let active = c2.fetch_add(1, Ordering::AcqRel) + 1;
                m2.fetch_max(active, Ordering::AcqRel);
                let _ = ready.up(true, || {});
                c2.fetch_sub(1, Ordering::AcqRel);
            })
        });

        stopped_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("stop callback fired before source parked");
        allow_park_tx.send(()).unwrap();

        assert!(switcher.join().unwrap());
        assert!(first_exited.load(Ordering::Acquire));
        assert_eq!(max_concurrent.load(Ordering::Acquire), 1);
    }

    #[test]
    fn window_events_since_flags_full_scan_for_zero_id_open_modal_window_list_and_disconnect() {
        let machine = DesktopState::default();
        machine.publish(Event::Connected);
        let base = machine.snapshot().epoch;

        let w1 = Window { pid: 7, id: 10 };
        let w2 = Window { pid: 7, id: 11 };
        machine.publish(Event::Open(w1));
        machine.publish(Event::Modal(w2));
        machine.publish(Event::Close(w1));
        let (opened, full) = machine.window_events_since(base);
        assert_eq!(opened, vec![w1, w2]);
        assert!(!full);
        let (_, lifecycle) = machine.window_lifecycle_since(base).expect("lifecycle");
        assert_eq!(lifecycle, vec![(w1, true), (w2, true), (w1, false)]);

        for event in [
            Event::Open(Window { pid: 7, id: 0 }),
            Event::Modal(Window { pid: 7, id: 0 }),
            Event::WindowList,
            Event::Disconnected,
        ] {
            let before = machine.snapshot().epoch;
            machine.publish(event);
            let (opened, full) = machine.window_events_since(before);
            assert!(opened.is_empty(), "{event:?}");
            assert!(full, "{event:?} must request full scan");
            assert!(
                machine.window_lifecycle_since(before).is_none(),
                "{event:?} must invalidate incremental lifecycle replay"
            );
            if event == Event::Disconnected {
                machine.publish(Event::Connected);
            }
        }
    }

    #[test]
    fn open_windows_for_pid_lists_known_open_ids_and_forgets_closed_ones() {
        let machine = DesktopState::default();
        machine.seed([(window(11), Some((0, 0, 10, 10))), (window(0), None)]);
        machine.adopt(window(12), None);
        machine.ignore_popup(13);
        assert_eq!(machine.open_windows_for_pid(1).ids, [11, 12]);
        machine.notice(Event::Close(window(11)), None);
        assert_eq!(machine.open_windows_for_pid(1).ids, [12]);
        assert_eq!(
            machine.open_windows_for_pid(0),
            OpenWindowsForPid::default()
        );
    }

    /// A close notice that names no window may refer to a window no open
    /// notice or adopter announced: the window an active loan guards, the
    /// focused window, or a modal. Each one must still be checked, and a loan
    /// on an unknown window of the process leaves nothing to check.
    #[test]
    fn open_windows_for_pid_unions_loan_target_focus_and_modal() {
        let (pid, other) = (4242, 77);
        let machine = DesktopState::default();
        machine.seed([]);
        machine.notice(Event::Modal(Window { pid, id: 303 }), None);
        assert!(machine.is_open(303), "a modal opens with its own notice");
        machine.notice(Event::Focus(Window { pid, id: 304 }), None);
        assert!(
            !machine.is_open(304),
            "focus may precede the open notice, which must stay news"
        );
        machine.lock().loan = Some(Loan::holding_for_test(Window { pid, id: 301 }));
        let known = machine.open_windows_for_pid(pid);
        assert_eq!(known.ids, [301, 303, 304]);
        assert!(!known.unscoped_loan);
        assert!(machine.open_windows_for_pid(other).ids.is_empty());

        let unscoped = DesktopState::default();
        unscoped.lock().loan = Some(Loan::holding_for_test(Window { pid, id: 0 }));
        let known = unscoped.open_windows_for_pid(pid);
        assert!(known.ids.is_empty());
        assert!(known.unscoped_loan);
        assert!(!unscoped.open_windows_for_pid(other).unscoped_loan);
    }

    /// An adopted window keeps its owner, so another process's id-less close
    /// never lists it.
    #[test]
    fn open_windows_for_pid_never_lists_another_process_window() {
        let (a, b) = (100, 200);
        let machine = DesktopState::default();
        machine.seed([(Window { pid: a, id: 1 }, None)]);
        machine.adopt(Window { pid: b, id: 2 }, None);
        machine.notice(Event::Open(Window { pid: b, id: 3 }), RECT);
        machine.adopt_with(Window { pid: b, id: 4 }, || None);
        assert_eq!(machine.open_windows_for_pid(a).ids, [1]);
        assert_eq!(machine.open_windows_for_pid(b).ids, [2, 3, 4]);
    }
    #[test]
    fn ready_up_false_never_latches_running_and_allows_retry() {
        let machine: &'static DesktopState = Box::leak(Box::default());
        let wait = Duration::from_secs(5);
        let accepted = Arc::new(AtomicBool::new(true));
        let stop_called = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);

        let acc = Arc::clone(&accepted);
        let sc = Arc::clone(&stop_called);
        let connected = machine.feed("unsubscribed", 11, wait, move |ready| {
            let ok = ready.up(false, move || {
                sc.store(true, Ordering::Release);
            });
            acc.store(ok, Ordering::Release);
            let _ = done_tx.try_send(());
        });
        assert!(!connected);
        assert!(!accepted.load(Ordering::Acquire));
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!stop_called.load(Ordering::Acquire));
        assert!(!machine.snapshot().connected);

        let deadline = Instant::now() + Duration::from_secs(2);
        while machine.lock().live_source.is_some() {
            assert!(Instant::now() < deadline, "abandoned source must exit");
            thread::sleep(Duration::from_millis(2));
        }
        {
            let state = machine.lock();
            assert_eq!(state.source, 0);
            assert!(!state.covers_scope(11));
        }

        // Subsequent watch for the same scope retries immediately and connects.
        assert!(machine.feed("recover", 11, wait, |ready| {
            let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
            if ready.up(true, move || {
                let _ = stop_tx.try_send(());
            }) {
                let _ = stop_rx.recv();
            }
        }));
        assert!(machine.snapshot().connected);
        assert!(!machine.feed("stop", 0, wait, |_| {}));
    }

    #[test]
    fn backoff_does_not_latch_running_and_retries_to_connected() {
        let machine: &'static DesktopState = Box::leak(Box::default());
        let wait = Duration::from_secs(5);
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (resume_tx, resume_rx) = mpsc::sync_channel::<()>(1);

        let started = Instant::now();
        let connected = machine.feed("retryable", 12, wait, move |ready| {
            let retry = ready.backoff(|| {}).expect("initial backoff accepted");
            let _ = entered_tx.try_send(());
            resume_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let ready = retry.begin().expect("retry resumed");
            let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
            if ready.up(true, move || {
                let _ = stop_tx.try_send(());
            }) {
                let _ = stop_rx.recv();
            }
        });
        assert!(!connected);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "feed must return promptly when source enters backoff: {:?}",
            started.elapsed()
        );
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        {
            let state = machine.lock();
            assert!(!state.view.connected);
            assert!(state.covers_scope(12));
            let live = state.live_source.as_ref().expect("live source in backoff");
            assert_eq!(live.scope, 12);
            assert!(matches!(live.phase, SourcePhase::Backoff(_)));
        }

        // Same-scope feed during backoff returns false without spawning a duplicate.
        let dup_started = Instant::now();
        assert!(!machine.feed("dup", 12, wait, |_| {
            panic!("must not spawn duplicate source during backoff");
        }));
        assert!(dup_started.elapsed() < Duration::from_millis(500));

        // Once backoff ends and the retry succeeds, desktop becomes connected.
        resume_tx.send(()).unwrap();
        assert!(machine
            .until(Instant::now() + Duration::from_secs(2), |s| s
                .connected
                .then_some(()))
            .is_some());
        assert!(matches!(
            machine.lock().live_source.as_ref().map(|l| &l.phase),
            Some(SourcePhase::Running(_))
        ));
        assert!(!machine.feed("stop", 0, wait, |_| {}));
    }

    #[test]
    fn switching_during_backoff_wakes_and_joins_promptly() {
        let machine: &'static DesktopState = Box::leak(Box::default());
        let wait = Duration::from_secs(5);
        let current = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));
        let stop_called = Arc::new(AtomicBool::new(false));
        let exited = Arc::new(AtomicBool::new(false));
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);

        let c1 = Arc::clone(&current);
        let m1 = Arc::clone(&max_concurrent);
        let sc = Arc::clone(&stop_called);
        let ex = Arc::clone(&exited);
        assert!(!machine.feed("backing-off", 13, wait, move |ready| {
            let active = c1.fetch_add(1, Ordering::AcqRel) + 1;
            m1.fetch_max(active, Ordering::AcqRel);
            let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
            let _retry = ready
                .backoff(move || {
                    sc.store(true, Ordering::Release);
                    let _ = stop_tx.try_send(());
                })
                .expect("backoff accepted");
            let _ = entered_tx.try_send(());
            let _ = stop_rx.recv_timeout(Duration::from_secs(60));
            ex.store(true, Ordering::Release);
            c1.fetch_sub(1, Ordering::AcqRel);
        }));
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let c2 = Arc::clone(&current);
        let m2 = Arc::clone(&max_concurrent);
        let switch_started = Instant::now();
        assert!(machine.feed("next", 14, wait, move |ready| {
            let active = c2.fetch_add(1, Ordering::AcqRel) + 1;
            m2.fetch_max(active, Ordering::AcqRel);
            let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
            if ready.up(true, move || {
                let _ = stop_tx.try_send(());
            }) {
                let _ = stop_rx.recv();
            }
            c2.fetch_sub(1, Ordering::AcqRel);
        }));
        assert!(
            switch_started.elapsed() < Duration::from_millis(500),
            "switching out of backoff must exit promptly: {:?}",
            switch_started.elapsed()
        );
        assert!(stop_called.load(Ordering::Acquire));
        assert!(exited.load(Ordering::Acquire));
        assert_eq!(max_concurrent.load(Ordering::Acquire), 1);
        assert!(!machine.feed("stop", 0, wait, |_| {}));
    }

    #[test]
    fn dropping_retry_abandons_backoff_and_drops_stop_outside_lock() {
        struct LockCheckGuard {
            machine: &'static DesktopState,
            unlocked: Arc<AtomicBool>,
            done_tx: mpsc::SyncSender<()>,
        }
        impl Drop for LockCheckGuard {
            fn drop(&mut self) {
                self.unlocked
                    .store(self.machine.state.try_lock().is_ok(), Ordering::Release);
                let _ = self.done_tx.try_send(());
            }
        }

        let machine: &'static DesktopState = Box::leak(Box::default());
        let unlocked = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let guard = LockCheckGuard {
            machine,
            unlocked: Arc::clone(&unlocked),
            done_tx,
        };
        assert!(!machine.feed(
            "abandon-backoff",
            15,
            Duration::from_secs(5),
            move |ready| {
                let retry = ready
                    .backoff(move || {
                        let _ = &guard;
                    })
                    .expect("backoff accepted");
                let _ = release_rx.recv_timeout(Duration::from_secs(2));
                drop(retry);
            }
        ));

        release_tx.send(()).unwrap();
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("backoff stop closure dropped on Retry::drop");
        assert!(
            unlocked.load(Ordering::Acquire),
            "abandon_source must drop Backoff stop outside state lock"
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while machine.lock().live_source.is_some() {
            assert!(
                Instant::now() < deadline,
                "abandoned backoff source must exit"
            );
            thread::sleep(Duration::from_millis(2));
        }
        let state = machine.lock();
        assert_eq!(state.source, 0);
        assert!(!state.view.connected);
        assert!(!state.covers_scope(15));
    }

    #[test]
    fn ready_up_false_drops_stop_outside_state_lock() {
        struct LockCheckGuard {
            machine: &'static DesktopState,
            unlocked: Arc<AtomicBool>,
            done_tx: mpsc::SyncSender<()>,
        }
        impl Drop for LockCheckGuard {
            fn drop(&mut self) {
                self.unlocked
                    .store(self.machine.state.try_lock().is_ok(), Ordering::Release);
                let _ = self.done_tx.try_send(());
            }
        }

        let machine: &'static DesktopState = Box::leak(Box::default());
        let unlocked = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
        let guard = LockCheckGuard {
            machine,
            unlocked: Arc::clone(&unlocked),
            done_tx,
        };
        assert!(
            !machine.feed("up-false-lock", 16, Duration::from_secs(5), move |ready| {
                assert!(!ready.up(false, move || {
                    let _ = &guard;
                }));
            })
        );
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("stop closure dropped on Ready::up(false)");
        assert!(
            unlocked.load(Ordering::Acquire),
            "Ready::up(false) must drop stop closure outside state lock"
        );
    }

    #[test]
    fn begin_retry_keeps_earlier_waiter_disconnected_and_new_waiters_non_blocking() {
        let machine: &'static DesktopState = Box::leak(Box::default());
        let wait = Duration::from_secs(5);
        let (in_backoff_tx, in_backoff_rx) = mpsc::sync_channel::<()>(1);
        let (resume_tx, resume_rx) = mpsc::sync_channel::<()>(1);
        let (retrying_tx, retrying_rx) = mpsc::sync_channel::<()>(1);
        let (connect_tx, connect_rx) = mpsc::sync_channel::<()>(1);

        assert!(!machine.feed("retry-nonblock", 17, wait, move |ready| {
            let retry = ready.backoff(|| {}).expect("backoff accepted");
            let _ = in_backoff_tx.try_send(());
            resume_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let ready = retry.begin().expect("retry resumed");
            assert!(ready.is_current());
            let _ = retrying_tx.try_send(());
            connect_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
            if ready.up(true, move || {
                let _ = stop_tx.try_send(());
            }) {
                let _ = stop_rx.recv();
            }
        }));
        in_backoff_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let (id, earlier_reported) = {
            let state = machine.lock();
            let live = state.live_source.as_ref().expect("live source");
            (live.id, Arc::clone(&live.reported))
        };
        assert_eq!(
            earlier_reported.load(Ordering::Acquire),
            REPORT_DISCONNECTED
        );

        resume_tx.send(()).unwrap();
        retrying_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Earlier waiter slot remains REPORT_DISCONNECTED even after begin_retry()
        // replaces `live.reported` with a fresh REPORT_PENDING slot.
        {
            let state = machine.lock();
            let live = state.live_source.as_ref().expect("live source");
            assert!(!Arc::ptr_eq(&earlier_reported, &live.reported));
            assert_eq!(live.reported.load(Ordering::Acquire), REPORT_PENDING);
            assert!(matches!(
                live.phase,
                SourcePhase::Starting {
                    timed_out: true,
                    ..
                }
            ));
        }
        assert_eq!(
            earlier_reported.load(Ordering::Acquire),
            REPORT_DISCONNECTED
        );
        assert!(!machine.wait_for_source(id, &earlier_reported, Instant::now() + wait));

        // Same-scope synchronous feed during retry must return false immediately.
        let same_started = Instant::now();
        assert!(!machine.feed("same-retry", 17, wait, |_| {
            panic!("must not spawn duplicate during retry");
        }));
        assert!(
            same_started.elapsed() < Duration::from_millis(500),
            "same-scope feed blocked during retry: {:?}",
            same_started.elapsed()
        );

        // Once the retry completes, desktop flips connected asynchronously.
        connect_tx.send(()).unwrap();
        assert!(machine
            .until(Instant::now() + Duration::from_secs(2), |s| s
                .connected
                .then_some(()))
            .is_some());
        assert!(!machine.feed("stop", 0, wait, |_| {}));
    }

    #[test]
    fn ready_is_current_reflects_supersession() {
        let machine: &'static DesktopState = Box::leak(Box::default());
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (check_tx, check_rx) = mpsc::sync_channel::<()>(1);
        let (was_current_tx, was_current_rx) = mpsc::sync_channel::<(bool, bool)>(1);

        let _ = machine.feed("first", 18, Duration::from_millis(20), move |ready| {
            let before = ready.is_current();
            let _ = entered_tx.try_send(());
            check_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            let after = ready.is_current();
            let _ = was_current_tx.try_send((before, after));
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Supersede with a new scope while the first source is still Starting.
        assert!(!machine.feed("second", 19, Duration::ZERO, |_| {}));
        check_tx.send(()).unwrap();
        assert_eq!(
            was_current_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (true, false)
        );
    }

    #[test]
    fn rapid_a_b_a_switch_during_backoff_keeps_single_concurrency() {
        let machine: &'static DesktopState = Box::leak(Box::default());
        let wait = Duration::from_secs(5);
        let current = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));
        let b_ran = Arc::new(AtomicBool::new(false));
        let (a_in_backoff_tx, a_in_backoff_rx) = mpsc::sync_channel::<()>(1);
        let (a_woke_tx, a_woke_rx) = mpsc::sync_channel::<()>(1);
        let (a_release_tx, a_release_rx) = mpsc::sync_channel::<()>(1);

        let c1 = Arc::clone(&current);
        let m1 = Arc::clone(&max_concurrent);
        assert!(!machine.feed("a1", 21, wait, move |ready| {
            let active = c1.fetch_add(1, Ordering::AcqRel) + 1;
            m1.fetch_max(active, Ordering::AcqRel);
            let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
            let _retry = ready
                .backoff(move || {
                    let _ = stop_tx.try_send(());
                })
                .expect("backoff accepted");
            let _ = a_in_backoff_tx.try_send(());
            let _ = stop_rx.recv_timeout(Duration::from_secs(5));
            let _ = a_woke_tx.try_send(());
            let _ = a_release_rx.recv_timeout(Duration::from_secs(5));
            c1.fetch_sub(1, Ordering::AcqRel);
        }));
        a_in_backoff_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap();

        let b_flag = Arc::clone(&b_ran);
        let t_b = thread::spawn(move || {
            machine.feed("b", 22, wait, move |_ready| {
                b_flag.store(true, Ordering::Release);
            })
        });
        a_woke_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // While A1 is stopping and B is pending, switch back to A2.
        let c2 = Arc::clone(&current);
        let m2 = Arc::clone(&max_concurrent);
        let t_a2 = thread::spawn(move || {
            machine.feed("a2", 21, wait, move |ready| {
                let active = c2.fetch_add(1, Ordering::AcqRel) + 1;
                m2.fetch_max(active, Ordering::AcqRel);
                let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
                if ready.up(true, move || {
                    let _ = stop_tx.try_send(());
                }) {
                    let _ = stop_rx.recv();
                }
                c2.fetch_sub(1, Ordering::AcqRel);
            })
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !machine
            .lock()
            .pending_source
            .as_ref()
            .is_some_and(|p| p.scope == 21)
        {
            assert!(Instant::now() < deadline, "A2 must replace pending B");
            thread::sleep(Duration::from_millis(2));
        }

        a_release_tx.send(()).unwrap();
        assert!(!t_b.join().unwrap());
        assert!(t_a2.join().unwrap());
        assert!(
            !b_ran.load(Ordering::Acquire),
            "superseded pending B must be collapsed without spawning"
        );
        assert_eq!(max_concurrent.load(Ordering::Acquire), 1);
        assert!(machine.snapshot().connected);
        assert!(!machine.feed("stop", 0, wait, |_| {}));
    }

    #[test]
    fn publish_and_notice_ignore_disconnect_while_running_and_forced_disconnect_replans() {
        let machine: &'static DesktopState = Box::leak(Box::default());
        let wait = Duration::from_secs(5);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        // Simulate Linux/Windows no-op stop closure while parked on `release_rx`.
        assert!(machine.feed("noop-stop", 30, wait, move |ready| {
            if ready.up(true, || {}) {
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            }
        }));
        assert!(machine.snapshot().connected);

        // External Connected/Disconnected via publish/notice must be ignored
        // while a managed source is active, so a subsequent same-scope feed
        // never triggers StopAndJoin against a no-op stop closure.
        machine.publish(Event::Disconnected);
        machine.notice(Event::Disconnected, None);
        assert!(machine.snapshot().connected);
        let started = Instant::now();
        assert!(machine.feed("noop-stop-again", 30, wait, |_| {
            panic!("must not respawn while Running remains connected");
        }));
        assert!(started.elapsed() < Duration::from_millis(500));

        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while machine.lock().live_source.is_some() {
            assert!(Instant::now() < deadline, "noop-stop thread must exit");
            thread::sleep(Duration::from_millis(2));
        }

        // If internal state is ever forced disconnected while Running, feed
        // stops and replaces the source instead of staying latched.
        let replaced = Arc::new(AtomicBool::new(false));
        assert!(machine.feed("stoppable", 31, wait, |ready| {
            let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
            if ready.up(true, move || {
                let _ = stop_tx.try_send(());
            }) {
                let _ = stop_rx.recv();
            }
        }));
        machine.lock().view.connected = false;
        let rep = Arc::clone(&replaced);
        assert!(machine.feed("replacement", 31, wait, move |ready| {
            rep.store(true, Ordering::Release);
            let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
            if ready.up(true, move || {
                let _ = stop_tx.try_send(());
            }) {
                let _ = stop_rx.recv();
            }
        }));
        assert!(replaced.load(Ordering::Acquire));
        assert!(machine.snapshot().connected);
        assert!(!machine.feed("stop", 0, wait, |_| {}));
    }

    #[test]
    fn merge_seed_preserves_adopted_windows_and_muted_menus_and_updates_bounds() {
        let machine = DesktopState::default();
        machine.publish(Event::Connected);
        let listed_epoch = machine.snapshot().windows_epoch;
        machine.list(listed_epoch, [100]);
        assert!(machine.listed(listed_epoch).is_some());
        machine.adopt(Window { pid: 9, id: 100 }, Some((0, 0, 100, 100)));
        machine.adopt(Window { pid: 9, id: 200 }, None);
        machine.mute_menu(100, 7);

        machine.merge_seed([
            (Window { pid: 9, id: 100 }, Some((10, 20, 300, 400))),
            (Window { pid: 9, id: 300 }, Some((5, 5, 50, 50))),
            (Window { pid: 9, id: 0 }, None),
        ]);

        assert!(machine.listed(listed_epoch).is_none());
        assert!(machine.is_open(100));
        assert!(machine.is_open(200));
        assert!(machine.is_open(300));
        assert!(!machine.is_open(0));
        assert!(machine.unmute_menu(100, 7));

        // Updated bounds on 100 suppress an identical Configure notice.
        let epoch = machine.snapshot().epoch;
        machine.notice(
            Event::Configure(Window { pid: 9, id: 100 }),
            Some((10, 20, 300, 400)),
        );
        assert_eq!(machine.snapshot().epoch, epoch);
    }
}

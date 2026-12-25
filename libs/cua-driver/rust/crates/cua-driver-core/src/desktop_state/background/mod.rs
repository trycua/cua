// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One event stream per physical desktop, shared by all registries. A wake
//! is a reason to re-read the native fact, never proof of input delivery.
//! See cua-driver/models/desktop_state.tla for the admission/cleanup boundary.

mod activation;
pub use activation::{Decision, UndoWatch};
mod feed;
pub use feed::{Bounds, Ready};
mod focus;
mod order;
pub use order::{FocusOps, OrderWatch};
mod suppression;
pub use suppression::{ForegroundHold, SuppressionFlags, SuppressionLease};
mod watch;
use super::{DesktopMode, Dispatch};
use focus::Loan;
pub(super) use focus::Owner;
pub use focus::{
    request, FocusCleanupError, Mode, OnDialog, PendingRelease, Release, Worker,
    MAX_BORROW_DURATION, MAX_IDLE_GAP,
};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
pub use watch::{DesktopUpdate, DesktopWatch, FrameHandle, Repaint};

/// Zero denotes a field the OS could not supply (e.g. process activation
/// before a key-window notification). Unknown fields never prove identity.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub pid: u32,
    pub id: u64,
}

impl Window {
    // A notification can retire a hint or prompt a native readback. PID
    // lookup can fail after destruction. A known different PID always wins.
    fn matches_notice(self, notice: Window) -> bool {
        if notice.id == 0 {
            return notice.pid != 0 && self.pid == notice.pid;
        }
        self.id == notice.id && (self.pid == 0 || notice.pid == 0 || self.pid == notice.pid)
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
struct State {
    view: DesktopSnapshot,
    // Structural events alone. No pixels, AX data, strings or caller tokens.
    changes: VecDeque<(u64, Instant, Event)>,
    loan: Option<Loan>,
}

#[derive(Default)]
pub struct BackgroundMachine {
    isolated: AtomicBool,
    order: Mutex<order::WatchTable>,
    detached: Mutex<Option<suppression::Pending>>,
    suppression: OnceLock<std::sync::Arc<suppression::Dispatcher>>,
    activation: std::sync::atomic::AtomicU64,
    feeder: OnceLock<fn(Window)>,
    source_transition: Mutex<()>,
    source: Mutex<Option<feed::Slot>>,
    filter: Mutex<feed::Filter>,
    foreground_holds: Mutex<usize>,
    state: Mutex<State>,
    changed: Condvar,
    wake: Notify,
}

static DESKTOP: OnceLock<BackgroundMachine> = OnceLock::new();

pub fn desktop() -> &'static BackgroundMachine {
    DESKTOP.get_or_init(BackgroundMachine::default)
}

/// Native readers can subscribe without entering isolation. The physical
/// lane serializes action transitions. An idle foreground action never
/// initializes the machine, takes its lock or changes a generation.
enum Isolation<'a> {
    Idle,
    Isolated(&'a BackgroundMachine),
}

fn isolation() -> Isolation<'static> {
    DESKTOP
        .get()
        .map_or(Isolation::Idle, BackgroundMachine::isolation)
}

/// A successor that just acquired the lane wins over a passive handback,
/// whether it will borrow focus again or leave the target in front.
pub(crate) fn acquired() {
    if let Isolation::Isolated(machine) = isolation() {
        machine.supersede();
    }
}

pub(super) fn handoff() {
    if let Isolation::Isolated(machine) = isolation() {
        machine.leave();
    }
}

impl BackgroundMachine {
    fn isolation(&self) -> Isolation<'_> {
        if self.isolated.load(Ordering::Acquire) {
            Isolation::Isolated(self)
        } else {
            Isolation::Idle
        }
    }

    pub(super) fn enter(&self) -> &Self {
        self.isolated.store(true, Ordering::Release);
        self
    }

    fn leave(&self) {
        if self.isolated.swap(false, Ordering::AcqRel) {
            self.retire_watches();
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Registry construction only installs the hook. Start native services
    /// at the first authorized view or action, never on discovery.
    pub fn install(&self, feed: fn(Window)) {
        let _ = self.feeder.set(feed);
    }

    pub(super) fn watch(&self, target: Window) {
        if let Some(feed) = self.feeder.get() {
            feed(target);
        }
    }

    pub(super) fn observe_target(&self, target: Window) {
        // A read can start the first subscription but must not retarget a
        // worker's AX feed, even between lane acquisition and Worker::begin.
        if target.pid == 0 {
            return;
        }
        let state = self.lock();
        if state.loan.is_some() {
            return;
        }
        let Some(_lease) = crate::tool::DesktopLease::try_claim() else {
            return;
        };
        drop(state);
        self.watch(target);
    }

    pub fn snapshot(&self) -> DesktopSnapshot {
        self.lock().view
    }

    fn notify(&self) {
        self.changed.notify_all();
        self.wake.notify_waiters();
    }

    /// The feeder and native send admission share this linearization point.
    /// Never call a platform, invoke a client or wait for I/O under the lock.
    pub fn publish(&self, event: Event) {
        let mut state = self.lock();
        let view = &mut state.view;
        view.sequence += 1;
        match event {
            Event::Paint(window) => view.paint = Some((window, view.sequence)),
            Event::Cursor => {}
            _ => {
                view.epoch += 1;
                let epoch = view.epoch;
                if matches!(
                    event,
                    Event::WindowList
                        | Event::Open(_)
                        | Event::Close(_)
                        | Event::Modal(_)
                        | Event::Disconnected
                ) {
                    view.windows_epoch = epoch;
                }
                match event {
                    Event::Focus(window) => {
                        view.focus = (window != Window::default()).then_some(window);
                        view.focus_epoch = epoch;
                    }
                    Event::Menu(window, true) => view.menu = Some(window),
                    Event::Menu(window, false) | Event::Close(window) => {
                        view.menu = view.menu.filter(|m| !m.matches_notice(window));
                        if matches!(event, Event::Close(_)) {
                            if view.focus.is_some_and(|f| f.matches_notice(window)) {
                                view.focus = None;
                                view.focus_epoch = epoch;
                            }
                            view.paint = view.paint.filter(|&(id, _)| id != window.id);
                        }
                    }
                    Event::Connected => view.connected = true,
                    Event::Disconnected => {
                        view.connected = false;
                        view.focus_epoch = epoch;
                        view.focus = None;
                        view.menu = None;
                        view.paint = None;
                    }
                    _ => {}
                }
                if state.changes.len() == 128 {
                    state.changes.pop_front();
                }
                state.changes.push_back((epoch, Instant::now(), event));
                if let Some(loan) = &mut state.loan {
                    loan.observe(event, epoch);
                }
            }
        }
        self.notify();
    }

    /// Subscribe before reading. An event between the read and park is
    /// already visible under the lock. Re-read once at the absolute deadline
    /// even on a host with missing or coalesced notifications.
    pub fn until<T>(
        &self,
        deadline: Instant,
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
            let state = self.lock();
            let remaining = deadline.saturating_duration_since(Instant::now());
            drop(
                self.changed
                    .wait_timeout_while(state, remaining, |s| s.view.sequence == before.sequence)
                    .unwrap_or_else(|p| p.into_inner()),
            );
        }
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

    /// Readback is mandatory even when an event names the desired target.
    /// A cached match from before the request cannot complete the wait.
    pub fn confirm(&self, deadline: Instant, mut matches: impl FnMut() -> bool) -> bool {
        let mut checked = None;
        self.until(deadline, |s| {
            let sample = checked != Some(s.epoch) || Instant::now() >= deadline;
            checked = Some(s.epoch);
            (sample && matches()).then_some(())
        })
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
        let mut checked = 0;
        self.until(deadline, |now| {
            let matched = now.focus_epoch > before.focus_epoch
                && now.focus.is_some_and(|w| target.matches_notice(w));
            let sample = Instant::now() >= deadline || (matched && now.epoch != checked);
            checked = now.epoch;
            (sample && read()).then_some(())
        })
        .is_some()
    }

    /// A reason to sample the UI again. A paint belongs to the specific
    /// surface. A menu or new window may belong to a sibling of that surface.
    /// Neither notification establishes that the action succeeded.
    pub fn reaction_since(&self, before: DesktopSnapshot, target: Window, end: Instant) -> bool {
        self.snapshot()
            .paint
            .is_some_and(|(id, seq)| target.id != 0 && id == target.id && seq > before.sequence)
            || self.change_since(before.epoch, end, target.pid).is_some()
    }

    pub fn change_since(&self, epoch: u64, until: Instant, pid: u32) -> Option<Event> {
        self.lock().changes.iter().find_map(|&(at, time, event)| {
            (at > epoch
                && time <= until
                && matches!(event,
                    Event::Open(w) | Event::Close(w) | Event::Modal(w) | Event::Menu(w,true)
                        if w.pid == pid && pid != 0
                ))
            .then_some(event)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscriptions_do_not_enter_isolation_and_handoff_retires_watches_once() {
        let desktop = BackgroundMachine::default();
        let _watch = desktop.subscribe();
        desktop.publish(Event::Connected);
        assert!(matches!(desktop.isolation(), Isolation::Idle));
        desktop.note_activation();
        assert_eq!(desktop.activation(), 0);

        desktop.detach(None, Instant::now() + Duration::from_secs(1));
        assert!(desktop.has_detached());
        assert!(matches!(desktop.isolation(), Isolation::Isolated(_)));
        desktop.leave();
        assert!(!desktop.has_detached());
        assert!(matches!(desktop.isolation(), Isolation::Idle));
        desktop.leave();
        desktop.note_activation();
        assert_eq!(desktop.activation(), 1);
    }
}

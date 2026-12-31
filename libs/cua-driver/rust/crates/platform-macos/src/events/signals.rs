// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What the watched app itself reports about activation, its key window, its
//! focused element, values, selection and titles, for a caller that waits for the
//! effect of its own action.
//!
//! These notices are counted here, on the callback thread and without IPC. They
//! never reach `cua-ax-dispatch` and never move `DesktopState::epoch`: a page
//! that changes values all the time is not a desktop change. Menus and windows
//! are desktop changes, so their waits use `desktop()` instead.
//!
//! A caller arms an [`AxWait`] BEFORE it posts the action, so a notice from
//! before the action never ends the wait and one that races it is not lost. An
//! app that sends no notice (no AX observer, a toolkit that posts none) costs
//! the caller its bounded cap.

use std::{
    sync::{Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

const KINDS: usize = 9;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AxSignal {
    Activated,
    Deactivated,
    /// The app's focused or main window changed.
    KeyWindow,
    FocusedElement,
    ValueChanged,
    Selection,
    /// A window or another element got a new title.
    Title,
    Destroyed,
    /// The displays or the login session's screens changed. macOS reports it,
    /// not an app; see [`note_displays`].
    Displays,
}

impl AxSignal {
    fn of(notification: &str) -> Option<Self> {
        Some(match notification {
            "AXApplicationActivated" => Self::Activated,
            "AXApplicationDeactivated" => Self::Deactivated,
            "AXFocusedWindowChanged" | "AXMainWindowChanged" => Self::KeyWindow,
            "AXFocusedUIElementChanged" => Self::FocusedElement,
            "AXValueChanged" => Self::ValueChanged,
            "AXSelectedChildrenChanged" | "AXSelectedRowsChanged" => Self::Selection,
            "AXTitleChanged" => Self::Title,
            "AXUIElementDestroyed" => Self::Destroyed,
            _ => return None,
        })
    }
}

/// Notices of one kind. One app is watched at a time, so one owner is enough:
/// `count` never goes back, and `from` is where `pid` took over.
#[derive(Clone, Copy, Debug)]
struct Slot {
    pid: u32,
    from: u64,
    count: u64,
}

type Slots = [Slot; KINDS];

pub(crate) struct AxSignals {
    slots: Mutex<Slots>,
    changed: Condvar,
}

static SIGNALS: AxSignals = AxSignals::new();

/// Count `notification` from `pid` and wake its waiters. No IPC, no other lock.
pub(super) fn note(pid: u32, notification: &str) {
    if let Some(signal) = AxSignal::of(notification) {
        SIGNALS.notify(pid, signal);
    }
}

/// Count a display reconfiguration, a screen that slept or woke, or a login
/// session that locked or unlocked, and wake the waits for one.
pub(crate) fn note_displays() {
    SIGNALS.notify(std::process::id(), AxSignal::Displays);
}

impl AxSignals {
    pub(crate) const fn new() -> Self {
        const EMPTY: Slot = Slot {
            pid: 0,
            from: 0,
            count: 0,
        };
        Self {
            slots: Mutex::new([EMPTY; KINDS]),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Slots> {
        self.slots.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn notify(&self, pid: u32, signal: AxSignal) {
        {
            let slot = &mut self.lock()[signal as usize];
            if slot.pid != pid {
                (slot.pid, slot.from) = (pid, slot.count);
            }
            slot.count += 1;
        }
        self.changed.notify_all();
    }

    pub(crate) fn arm(&self, pid: i32, signals: &'static [AxSignal]) -> AxWait<'_> {
        AxWait {
            hub: self,
            pid: u32::try_from(pid).unwrap_or(0),
            signals,
            since: self.lock().map(|slot| slot.count),
        }
    }
}

/// The first and the longest gap between two reads when no notice arrives. An
/// app can drop a notice, so the native fact is read again, ever more rarely.
const FIRST_REREAD: Duration = Duration::from_millis(5);
const LAST_REREAD: Duration = Duration::from_millis(40);
/// The shortest gap between two reads. A page can send notices without end;
/// they must not turn the wait into a busy loop over accessibility calls.
const NOTICE_GAP: Duration = Duration::from_millis(3);

/// One armed wait for notices of one app.
pub(crate) struct AxWait<'a> {
    hub: &'a AxSignals,
    pid: u32,
    signals: &'static [AxSignal],
    since: [u64; KINDS],
}

impl AxWait<'static> {
    /// Arm before the action whose effect is awaited.
    pub(crate) fn arm(pid: i32, signals: &'static [AxSignal]) -> Self {
        SIGNALS.arm(pid, signals)
    }

    /// Arm before a press or key post. Even events on another element can
    /// wake a reader, but only a fresh read can confirm the action.
    pub(crate) fn for_element(pid: i32) -> Self {
        Self::arm(
            pid,
            &[
                AxSignal::ValueChanged,
                AxSignal::Title,
                AxSignal::Selection,
                AxSignal::FocusedElement,
                AxSignal::Destroyed,
            ],
        )
    }

    /// Arm before a display is asked to change. The driver's own pid stands in
    /// for macOS: the driver never counts accessibility notices of its own.
    pub(crate) fn for_displays() -> Self {
        crate::os::screen::watch_displays();
        SIGNALS.arm(std::process::id() as i32, &[AxSignal::Displays])
    }
}

impl AxWait<'_> {
    fn noticed_in(&self, slots: &Slots) -> u64 {
        self.signals
            .iter()
            .map(|&signal| (slots[signal as usize], self.since[signal as usize]))
            .filter(|(slot, _)| slot.pid == self.pid && self.pid != 0)
            .map(|(slot, since)| slot.count - since.max(slot.from))
            .sum()
    }

    /// Park until the app sends an armed notice; `false` when `cap` ran out.
    pub(crate) fn arrived(&self, cap: Duration) -> bool {
        let silent = |slots: &mut Slots| self.noticed_in(slots) == 0;
        let (slots, _) = self
            .hub
            .changed
            .wait_timeout_while(self.hub.lock(), cap, silent)
            .unwrap_or_else(|e| e.into_inner());
        self.noticed_in(&slots) != 0
    }

    /// Park until a notice beyond `noticed`, or for `left`.
    fn park(&self, noticed: u64, left: Duration) {
        // The first notice wakes at once. Later ones share a read.
        let start = Instant::now();
        let earliest = if noticed == 0 {
            Duration::ZERO
        } else {
            left.min(NOTICE_GAP)
        };
        let mut slots = self.hub.lock();
        loop {
            let limit = if self.noticed_in(&slots) == noticed {
                left
            } else {
                earliest
            };
            let Some(remaining) = limit.checked_sub(start.elapsed()) else {
                return;
            };
            (slots, _) = self
                .hub
                .changed
                .wait_timeout(slots, remaining)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Ask `read`, with the number of notices since arming, now, on every
    /// further notice and a last time at `cap`, until it answers. `Again` may
    /// name the longest time until the next read.
    fn run<T>(&self, cap: Duration, mut read: impl FnMut(u64, bool) -> Look<T>) -> Option<T> {
        let deadline = Instant::now() + cap;
        let mut reread = FIRST_REREAD;
        loop {
            // Counted before the read, so a notice that races it wakes again.
            let noticed = self.noticed_in(&self.hub.lock());
            let expired = Instant::now() >= deadline;
            let within = match read(noticed, expired) {
                Look::Done(answer) => return Some(answer),
                Look::Again(within) => within.min(reread),
                Look::OnNotice(within) => within,
            };
            if expired {
                return None;
            }
            let left = deadline
                .saturating_duration_since(Instant::now())
                .min(within);
            reread = (reread * 2).min(LAST_REREAD);
            self.park(noticed, left);
        }
    }

    /// Read immediately and on new AX notifications. Some controls change
    /// their description silently, so make one final read at the cap. A
    /// zero cap requests just the synchronous read. The argument tells
    /// the reader when this is its last chance to flush buffered updates.
    pub(crate) fn readback<T>(
        &self,
        cap: Duration,
        mut read: impl FnMut(bool) -> Option<T>,
    ) -> Option<T> {
        self.run(cap, |_, last| {
            read(last).map_or(Look::OnNotice(Duration::MAX), Look::Done)
        })
    }

    /// Reserve the tail of the observation budget for the last AX call.
    /// A read started at the deadline would always be discarded as late.
    pub(crate) fn element_readback<T>(
        &self,
        budget: Duration,
        allow_wait: bool,
        mut read: impl FnMut(Instant, bool) -> Option<T>,
    ) -> Option<T> {
        let until =
            cua_driver_core::desktop_state::Dispatch::current().limit(Instant::now() + budget);
        let cap = if allow_wait {
            until
                .saturating_duration_since(Instant::now())
                .saturating_sub((budget / 4).min(Duration::from_millis(15)))
        } else {
            Duration::ZERO
        };
        self.readback(cap, |last| read(until, allow_wait && last))
    }

    /// Ask `read`, with the number of notices since arming, until it answers or
    /// `cap` ran out.
    pub(crate) fn until<T>(
        &self,
        cap: Duration,
        mut read: impl FnMut(u64) -> Option<T>,
    ) -> Option<T> {
        self.run(cap, |noticed, _| {
            read(noticed).map_or(Look::Again(Duration::MAX), Look::Done)
        })
    }

    /// The first answer of `read` that can be trusted. Once the app has sent a
    /// notice, two equal reads in a row suffice: each is a round trip through
    /// its main thread, so the second one follows whatever that thread still
    /// did after the notice. Without a notice, the answer must have held for
    /// `hold`.
    pub(crate) fn until_settled<T: PartialEq>(
        &self,
        cap: Duration,
        hold: Duration,
        read: impl FnMut() -> Option<T>,
    ) -> Option<T> {
        // A silent toggle must still have time to hold its value. Reserve
        // that interval and one AX round trip for the final observation.
        let last_start = Instant::now() + cap.saturating_sub(hold + FIRST_REREAD);
        self.held(
            cap,
            hold,
            true,
            |within| {
                let next = if within == Duration::MAX {
                    last_start
                        .checked_duration_since(Instant::now())
                        .unwrap_or(within)
                } else {
                    within
                };
                Look::OnNotice(next)
            },
            read,
        )
    }

    /// The first answer of `read` that held for the whole `hold`, for a state
    /// that something can still take back: a notice only brings the next read
    /// forward.
    pub(crate) fn until_unbroken<T: PartialEq>(
        &self,
        cap: Duration,
        hold: Duration,
        read: impl FnMut() -> Option<T>,
    ) -> Option<T> {
        self.held(cap, hold, false, Look::Again, read)
    }

    /// A condition that may need periodic reads even without a notice.
    pub(crate) fn until_held(
        &self,
        cap: Duration,
        hold: Duration,
        mut ready: impl FnMut() -> bool,
    ) -> bool {
        self.held(cap, hold, true, Look::Again, || ready().then_some(()))
            .is_some()
    }

    fn held<T: PartialEq>(
        &self,
        cap: Duration,
        hold: Duration,
        notice_suffices: bool,
        retry: impl Fn(Duration) -> Look<T>,
        mut read: impl FnMut() -> Option<T>,
    ) -> Option<T> {
        let mut held: Option<(T, Instant)> = None;
        self.run(cap, |noticed, _| {
            let Some(now) = read() else {
                held = None;
                return retry(Duration::MAX);
            };
            let (value, since) = match held.take() {
                Some((value, since)) if value == now => (value, since),
                _ => (now, Instant::now()),
            };
            let left = hold.saturating_sub(since.elapsed());
            if left.is_zero() || (notice_suffices && noticed > 0 && read().as_ref() == Some(&value))
            {
                return Look::Done(value);
            }
            held = Some((value, since));
            retry(left)
        })
    }
}

/// An [`AxWait`] as core waits on one: each further notice ends a wait, and so
/// does the time after which an app that sends none is read again.
pub(crate) struct AxNotices {
    wait: AxWait<'static>,
    seen: u64,
    reread: Duration,
}

impl AxNotices {
    pub(crate) fn arm(pid: i32, signals: &'static [AxSignal]) -> Self {
        Self {
            wait: AxWait::arm(pid, signals),
            seen: 0,
            reread: FIRST_REREAD,
        }
    }
}

impl AxNotices {
    pub(crate) fn wait(&mut self, limit: Duration) {
        self.wait.park(self.seen, limit.min(self.reread));
        self.reread = (self.reread * 2).min(LAST_REREAD);
        self.seen = self.wait.noticed_in(&self.wait.hub.lock());
    }
}

/// What one read said.
enum Look<T> {
    Done(T),
    /// No timer retries before the deadline or the end of a stability hold.
    OnNotice(Duration),
    /// Not yet. Read again within this time.
    Again(Duration),
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    const PID: u32 = 42;
    /// Only a wait that misses its answer runs this out.
    const CAP: Duration = Duration::from_secs(120);
    /// Far below [`CAP`], far above any stall of a loaded test host.
    const PROMPT: Duration = Duration::from_secs(30);

    /// Send `signals` from another thread a moment after the caller parks.
    fn soon<'s>(
        scope: &'s thread::Scope<'s, '_>,
        hub: &'s AxSignals,
        pid: u32,
        signal: AxSignal,
    ) -> thread::ScopedJoinHandle<'s, Instant> {
        scope.spawn(move || {
            thread::sleep(Duration::from_millis(30));
            let sent = Instant::now();
            hub.notify(pid, signal);
            sent
        })
    }

    #[test]
    fn every_subscribed_content_and_focus_notification_has_a_signal() {
        for (name, signal) in [
            ("AXApplicationActivated", AxSignal::Activated),
            ("AXApplicationDeactivated", AxSignal::Deactivated),
            ("AXFocusedWindowChanged", AxSignal::KeyWindow),
            ("AXMainWindowChanged", AxSignal::KeyWindow),
            ("AXFocusedUIElementChanged", AxSignal::FocusedElement),
            ("AXValueChanged", AxSignal::ValueChanged),
            ("AXSelectedChildrenChanged", AxSignal::Selection),
            ("AXSelectedRowsChanged", AxSignal::Selection),
            ("AXTitleChanged", AxSignal::Title),
            ("AXUIElementDestroyed", AxSignal::Destroyed),
        ] {
            assert_eq!(AxSignal::of(name), Some(signal), "{name}");
            assert!(super::super::NOTIFICATIONS.contains(&name), "{name}");
        }
        assert_eq!(AxSignal::of("AXMenuOpened"), None);
        assert_eq!(AxSignal::of("AXMoved"), None);
    }

    #[test]
    fn a_notice_wakes_the_waiter_long_before_the_cap() {
        let hub = AxSignals::new();
        // One prompt try shows the latency; slower ones are host load.
        let prompt = (0..100).any(|_| {
            let wait = hub.arm(PID as i32, &[AxSignal::Activated]);
            let took = thread::scope(|scope| {
                let sender = soon(scope, &hub, PID, AxSignal::Activated);
                assert!(wait.arrived(CAP));
                let woke = Instant::now();
                woke.saturating_duration_since(sender.join().unwrap())
            });
            took < Duration::from_millis(20)
        });
        assert!(prompt, "no try woke within 20 ms");
    }

    #[test]
    fn a_notice_from_before_arming_is_not_an_answer() {
        let hub = AxSignals::new();
        hub.notify(PID, AxSignal::ValueChanged);
        hub.notify(PID, AxSignal::ValueChanged);
        let wait = hub.arm(PID as i32, &[AxSignal::ValueChanged]);
        let cap = Duration::from_millis(30);
        let start = Instant::now();
        assert!(!wait.arrived(cap));
        assert!(start.elapsed() >= cap);
        assert_eq!(wait.until(Duration::ZERO, Some), Some(0));
        hub.notify(PID, AxSignal::ValueChanged);
        assert!(wait.arrived(Duration::ZERO), "sent between arm and wait");
        assert_eq!(wait.until(Duration::ZERO, Some), Some(1));
    }

    #[test]
    fn a_state_that_can_be_taken_back_must_hold_whatever_the_app_announces() {
        let hub = AxSignals::new();
        let wait = hub.arm(PID as i32, &[AxSignal::Activated]);
        hub.notify(PID, AxSignal::Activated);
        let hold = Duration::from_millis(40);
        let start = Instant::now();
        assert_eq!(wait.until_unbroken(CAP, hold, || Some(1)), Some(1));
        assert!(start.elapsed() >= hold);

        // A value that changes starts the hold again.
        let start = Instant::now();
        let changes = Duration::from_millis(20);
        let read = || Some(start.elapsed() >= changes);
        assert_eq!(wait.until_unbroken(CAP, hold, read), Some(true));
        assert!(start.elapsed() >= changes + hold);

        // The cap ends a state that never holds.
        let mut flips = 0;
        let cap = Duration::from_millis(60);
        let read = || {
            flips += 1;
            Some(flips)
        };
        assert_eq!(wait.until_unbroken(cap, hold, read), None);
    }

    #[test]
    fn a_stream_of_notices_does_not_turn_the_wait_into_a_busy_loop() {
        let hub = AxSignals::new();
        let wait = hub.arm(PID as i32, &[AxSignal::ValueChanged]);
        let cap = Duration::from_millis(60);
        let done = std::sync::atomic::AtomicBool::new(false);
        let mut reads = 0u128;
        thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    hub.notify(PID, AxSignal::ValueChanged);
                    thread::sleep(Duration::from_micros(200));
                }
            });
            let _ = wait.until(cap, |_| {
                reads += 1;
                None::<()>
            });
            done.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let most = cap.as_millis() / NOTICE_GAP.as_millis() + 3;
        assert!(reads <= most, "{reads} reads");
    }

    #[test]
    fn a_display_change_wakes_a_display_wait() {
        let _serial = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let wait = SIGNALS.arm(std::process::id() as i32, &[AxSignal::Displays]);
        crate::os::screen::report_display_change_for_test();
        assert!(wait.arrived(Duration::ZERO));
    }

    #[test]
    fn another_app_or_another_signal_does_not_end_the_wait() {
        let hub = AxSignals::new();
        hub.notify(PID, AxSignal::Activated);
        let wait = hub.arm(PID as i32, &[AxSignal::Activated]);
        hub.notify(PID, AxSignal::ValueChanged);
        hub.notify(PID + 1, AxSignal::Activated);
        assert!(!wait.arrived(Duration::from_millis(20)));
        // The first app is watched again; the other app's notice stays its own.
        hub.notify(PID, AxSignal::Activated);
        assert_eq!(wait.until(Duration::ZERO, Some), Some(1));
        for unknown in [0, -1] {
            hub.notify(0, AxSignal::Activated);
            assert!(!hub
                .arm(unknown, &[AxSignal::Activated])
                .arrived(Duration::ZERO));
        }
    }

    #[test]
    fn a_silent_app_costs_the_cap_and_is_read_at_growing_gaps() {
        let hub = AxSignals::new();
        let wait = hub.arm(PID as i32, &[AxSignal::ValueChanged]);
        let cap = Duration::from_millis(200);
        let start = Instant::now();
        let mut reads = 0;
        let answer = wait.until(cap, |noticed| {
            reads += 1;
            assert_eq!(noticed, 0);
            None::<()>
        });
        assert_eq!(answer, None);
        assert!(start.elapsed() >= cap);
        // 0, 5, 15, 35, 75, 115, 155, 195 and 200 ms. A loaded host reads less
        // often; a timer that fires early adds a read at the end.
        assert!((2..=12).contains(&reads), "{reads} reads");
    }

    #[test]
    fn element_readback_only_retries_on_a_new_notice_or_at_the_deadline() {
        let hub = AxSignals::new();
        let wait = hub.arm(PID as i32, &[AxSignal::Title]);
        let mut reads = 0;
        let answer = wait.readback(Duration::from_millis(50), |last| {
            reads += 1;
            assert_eq!(last, reads == 3);
            if reads == 1 {
                // A same-process notice racing the first read must wake
                // another read, but must not count as a change.
                hub.notify(PID, AxSignal::Title);
            }
            None::<()>
        });
        assert_eq!((answer, reads), (None, 3));
        let mut reads = 0;
        let _ = wait.element_readback(CAP, false, |_, last| {
            assert!(!last);
            reads += 1;
            None::<()>
        });
        assert_eq!(reads, 1);
    }

    #[test]
    fn a_silent_toggle_is_read_again_only_at_the_end_of_its_hold() {
        let hub = AxSignals::new();
        let wait = hub.arm(PID as i32, &[AxSignal::ValueChanged]);
        let mut reads = 0;
        let settled = wait.until_settled(CAP, Duration::from_millis(30), || {
            reads += 1;
            Some(true)
        });
        assert_eq!((settled, reads), (Some(true), 2));
    }

    #[test]
    fn a_fact_that_already_holds_returns_without_waiting() {
        let hub = AxSignals::new();
        let wait = hub.arm(PID as i32, &[AxSignal::ValueChanged]);
        let start = Instant::now();
        assert_eq!(wait.until(CAP, |_| Some("now")), Some("now"));
        assert!(wait.until_held(CAP, Duration::ZERO, || true));
        assert!(start.elapsed() < PROMPT);
    }

    #[test]
    fn an_unnoticed_change_is_still_read_before_the_cap() {
        let hub = AxSignals::new();
        let wait = hub.arm(PID as i32, &[AxSignal::ValueChanged]);
        let start = Instant::now();
        let landed = Duration::from_millis(25);
        assert!(wait
            .until(CAP, |_| (start.elapsed() >= landed).then_some(()))
            .is_some());
        assert!(start.elapsed() < PROMPT);
    }

    #[test]
    fn a_notice_replaces_the_hold_but_one_good_read_does_not() {
        let hub = AxSignals::new();
        let wait = hub.arm(PID as i32, &[AxSignal::FocusedElement]);
        // Silent: the fact must have held.
        let hold = Duration::from_millis(40);
        let start = Instant::now();
        assert!(wait.until_held(CAP, hold, || true));
        assert!(start.elapsed() >= hold);

        // Noticed: two reads in a row, and one no starts over.
        hub.notify(PID, AxSignal::FocusedElement);
        let mut reads = 0;
        let start = Instant::now();
        assert!(wait.until_held(CAP, CAP, || {
            reads += 1;
            reads == 1 || reads > 3
        }));
        assert_eq!(reads, 5, "a clobbered first read was accepted");
        assert!(start.elapsed() < PROMPT);
        assert!(!wait.until_held(Duration::from_millis(20), Duration::ZERO, || false));
    }

    #[test]
    fn a_notice_ends_a_hold_that_already_runs() {
        let hub = AxSignals::new();
        let wait = hub.arm(PID as i32, &[AxSignal::Selection]);
        let start = Instant::now();
        thread::scope(|scope| {
            soon(scope, &hub, PID, AxSignal::Selection);
            assert!(wait.until_held(CAP, CAP, || true));
        });
        assert!(start.elapsed() < PROMPT);
    }
}

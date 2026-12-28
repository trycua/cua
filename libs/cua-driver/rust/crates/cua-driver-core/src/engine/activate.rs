// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `bring_to_front`: put an app or one exact window in front, and say so only
//! when it was seen there.
//!
//! X11, Wayland and Windows confirm an activation in one native transaction.
//! macOS cannot: an accepted request is a receipt, activation leaves a
//! minimized window in the Dock, and AppKit, WindowServer and Accessibility
//! can each name another front window. [`bring_window`] is that workflow, over
//! the steps an [`AppFront`] offers.

use crate::{
    desktop_state::{desktop, DesktopSnapshot, Window},
    os_backend::{ActivateWindow, OsBackend, Refusal, WindowTarget},
    protocol::ToolResult,
    wire,
};
use std::time::{Duration, Instant};

pub(crate) async fn bring_to_front<B: OsBackend>(
    os: &B,
    target: ActivateWindow,
) -> Result<ToolResult, Refusal> {
    desktop().note_activation();
    Ok(wire::activation(os.bring_forward(&target).await?))
}

/// What asking for the front did, and what was seen of it afterwards.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Activation {
    pub pid: u32,
    /// `None` when a whole app was asked for.
    pub window: Option<u64>,
    /// The native route that was taken.
    pub path: &'static str,
    /// A native request was accepted, which alone proves nothing.
    pub accepted: bool,
    /// The target was seen in front.
    pub landed: bool,
    /// Its window was minimized, and no longer is.
    pub restored: bool,
    /// The windows in front before and after, where the OS says.
    pub previous: Option<u64>,
    pub now: Option<u64>,
    /// Which facts kept it from being seen in front.
    pub unmet: Vec<&'static str>,
    /// What else the caller should know, as a whole sentence.
    pub note: Option<String>,
}

/// The native steps of an activation that names the app and the window apart.
pub trait AppFront {
    /// The front process and window as every native source reports them.
    fn observe(&mut self, window: u64) -> FrontView;
    /// The app is the active one.
    fn frontmost(&mut self) -> bool;
    fn hidden(&mut self) -> bool;
    fn unhide(&mut self);
    /// Whether the window sits in the Dock; `None` when the app does not say.
    fn minimized(&mut self, window: u64) -> Option<bool>;
    /// Ask the app to take the window out of the Dock.
    fn unminimize(&mut self, window: u64);
    /// Ask a window that already is in front to be the key window too.
    fn make_key(&mut self, window: u64) -> bool;
    /// Ask for the app and exactly this window in front. `None` when the
    /// window is not the app's (any more), and nothing was asked for.
    fn request_window(&mut self, window: u64) -> Option<Requested>;
    /// The published name of the way the window came to the front.
    fn path(requested: Requested, raised: bool) -> &'static str;
    /// Raise the window among those of its app.
    fn raise(&mut self, window: u64) -> bool;
}

/// Which of the native requests for an exact window were accepted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Requested {
    /// The window server took the process to the front.
    pub process: bool,
    /// The window server made the window key.
    pub key: bool,
    /// The app activated itself.
    pub app: bool,
}

/// Bring one exact window to the front. A window that already is there is not
/// activated again: that would move the focus inside it.
pub fn bring_window<A: AppFront>(app: &mut A, target: WindowTarget) -> Activation {
    let window = target.window.0;
    let done = |path, accepted, seen: FrontView, minimized: Minimized, timed_out| {
        let mut unmet = seen.front(target, minimized).failing(timed_out);
        if minimized.now == Some(true) {
            unmet.push("not_minimized");
        }
        Activation {
            pid: target.pid.0,
            window: Some(window),
            path,
            accepted,
            landed: unmet.is_empty(),
            restored: minimized.restored,
            previous: None,
            now: seen.frontmost,
            note: seen.occluder.filter(|_| unmet.is_empty()).map(|over| {
                let (pid, window) = over.key();
                format!("Window {window} of pid {pid} lies over part of it.")
            }),
            unmet,
        }
    };
    if let Some((accepted, (seen, minimized))) = remains_front(
        app,
        |app| {
            let seen = app.observe(window);
            // Every other source still names a window that is sliding into the
            // Dock, so one that otherwise is front already is asked.
            let front = seen.already_front(target, Minimized::default());
            let now = front.then(|| app.minimized(window)).flatten();
            let minimized = Minimized {
                now,
                restored: false,
            };
            (seen, minimized)
        },
        |(seen, minimized)| seen.already_front(target, *minimized),
        |app| app.make_key(window),
    ) {
        return done("already_front", accepted, seen, minimized, false);
    }
    // A hidden app can ignore a request to restore a window.
    if app.hidden() {
        app.unhide();
    }
    // Activation leaves a minimized window in the Dock.
    let minimized = restore(app, window);
    let before = desktop().snapshot();
    let requested = app.request_window(window).unwrap_or_default();
    // An app that ignored the restore while it was hidden or inactive gets it
    // once more when it is active.
    let minimized = minimized.unless_stuck(|| {
        await_process(|| app.frontmost());
        restore(app, window).now
    });
    let raised = app.raise(window);
    let accepted = requested.process || requested.key || requested.app || raised;
    let (seen, timed_out) = await_window(app, target, before);
    // A slow app may have restored it in the meantime.
    let minimized = minimized.unless_stuck(|| app.minimized(window));
    done(
        A::path(requested, raised),
        accepted,
        seen,
        minimized,
        timed_out,
    )
}

/// Take the front for one action on an exact window, and say whether it was
/// seen there. A minimized window stays in the Dock.
pub fn borrow_window(app: &mut impl AppFront, target: WindowTarget) -> bool {
    let before = desktop().snapshot();
    if app.request_window(target.window.0).is_none() {
        return false;
    }
    app.raise(target.window.0);
    let (seen, timed_out) = await_window(app, target, before);
    !timed_out && seen.front(target, Minimized::default()).exact()
}

fn await_window(
    app: &mut impl AppFront,
    target: WindowTarget,
    before: DesktopSnapshot,
) -> (FrontView, bool) {
    let window = Window {
        pid: target.pid.0,
        id: target.window.0,
    };
    confirm_front(
        window,
        before,
        || app.observe(target.window.0),
        |seen| seen.front(target, Minimized::default()),
    )
}

// ── Windows in the Dock ──────────────────────────────────────────────────────

/// How long a window may take to reach the screen, out of the Dock or with a
/// switch to its Space.
const RESTORE_TIMEOUT: Duration = Duration::from_secs(1);
const RESTORE_POLL: Duration = Duration::from_millis(20);

/// What became of a window that may sit in the Dock.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Minimized {
    /// The last reading; `None` when it was not or could not be read.
    now: Option<bool>,
    /// It read minimized before the request and not minimized after it.
    restored: bool,
}

impl Minimized {
    /// `self`, or what `again` reads when the window still was minimized.
    fn unless_stuck(self, again: impl FnOnce() -> Option<bool>) -> Self {
        if self.now != Some(true) {
            return self;
        }
        let now = again();
        Self {
            now,
            restored: now == Some(false),
        }
    }
}

/// Ask `read` now, whenever the desktop changes, and at least each `tick`,
/// until it answers or `timeout` is over.
fn on_desktop_change<T>(
    timeout: Duration,
    tick: Duration,
    read: impl FnMut() -> Option<T>,
) -> Option<T> {
    desktop().poll(Instant::now() + timeout, tick, read)
}

/// Take a minimized window out of the Dock. Only a reading decides whether it
/// left, never the app's answer to the request. A window that does not read
/// minimized gets no request.
fn restore(app: &mut impl AppFront, window: u64) -> Minimized {
    let mut now = app.minimized(window);
    if now != Some(true) {
        return Minimized {
            now,
            restored: false,
        };
    }
    app.unminimize(window);
    let restored = on_desktop_change(RESTORE_TIMEOUT, RESTORE_POLL, || {
        now = app.minimized(window);
        (now == Some(false)).then_some(())
    })
    .is_some();
    Minimized { now, restored }
}

// ── Whether an exact window came to the front ────────────────────────────────

/// One reading of who is in front, from sources that can disagree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrontView {
    /// The active process as AppKit reports it.
    pub workspace_pid: Option<u32>,
    /// Whether WindowServer's front process owns the target.
    pub owner_in_front: Option<bool>,
    /// The window with the keyboard focus in the target's process.
    pub focused: Option<u64>,
    /// The frontmost ordinary window of any process.
    pub frontmost: Option<u64>,
    /// The first window of the target's process on the target's display.
    pub first_of_process: Option<u64>,
    /// The target is an ordinary window on screen.
    pub visible: bool,
    /// The frontmost window that lies over part of the target.
    pub occluder: Option<WindowTarget>,
}

impl FrontView {
    /// The process in front, unless WindowServer says that it is not `pid`.
    fn front_pid(&self, pid: u32) -> Option<u32> {
        match self.owner_in_front {
            Some(true) => Some(pid),
            Some(false) => None,
            None => self.workspace_pid,
        }
    }

    /// The target is the frontmost ordinary window of the desktop.
    fn is_frontmost(&self, window: u64) -> bool {
        self.visible && self.frontmost == Some(window)
    }

    fn front(&self, target: WindowTarget, minimized: Minimized) -> Front {
        let (pid, window) = (target.pid.0, target.window.0);
        Front {
            process_activated: self.front_pid(pid) == Some(pid),
            focused: self.focused == Some(window),
            // WindowServer still lists a window that is sliding into the Dock.
            front_in_process: self.visible
                && self.first_of_process == Some(window)
                && minimized.now != Some(true),
            unanimous: self.workspace_pid == Some(pid)
                && self.owner_in_front == Some(true)
                && self.is_frontmost(window),
        }
    }

    /// Whether there is nothing to activate. AppKit can still hold another app
    /// active, as during a relaunch.
    fn already_front(&self, target: WindowTarget, minimized: Minimized) -> bool {
        self.front(target, minimized).exact()
            && self.is_frontmost(target.window.0)
            && self.workspace_pid.is_none_or(|front| front == target.pid.0)
    }
}

// An accepted native request is only a receipt, so two independent
// observations must agree before a window counts as front.
// `crates/cua-driver-live/models/activation.tla` models [`Streak`].

const FRONT_TIMEOUT: Duration = Duration::from_millis(900);
const FRONT_POLL: Duration = Duration::from_millis(20);
const FRONT_STABLE: Duration = Duration::from_millis(100);

/// What one native observation shows about the window asked to the front.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Front {
    /// Its process is the active one.
    process_activated: bool,
    /// The exact window has the keyboard focus.
    focused: bool,
    /// It is visible and first among its process's windows on its display.
    front_in_process: bool,
    /// Every native source of the front process and window names it. Only
    /// this can shorten the stability window.
    unanimous: bool,
}

impl Front {
    /// Every fact that makes the exact window front holds.
    fn exact(self) -> bool {
        self.process_activated && self.focused && self.front_in_process
    }

    /// Which facts kept the window from being verified.
    fn failing(self, timed_out: bool) -> Vec<&'static str> {
        let facts = [
            (self.process_activated, "process_activated"),
            (self.focused, "focused"),
            (self.front_in_process, "front_in_process_on_display"),
            // The last read met every live fact, but verification stopped
            // before a second independent observation confirmed stability.
            (!(timed_out && self.exact()), "stability_confirmed"),
        ];
        facts
            .into_iter()
            .filter_map(|(holds, name)| (!holds).then_some(name))
            .collect()
    }
}

/// The early return for a window that already is front, by the adapter's own
/// `front`. `request` asks for what an observation cannot show. The
/// observation after it must still be front, or the caller takes the full
/// activation path. A window that is not front gets no early request.
fn remains_front<A, T>(
    app: &mut A,
    observe: impl Fn(&mut A) -> T,
    front: impl Fn(&T) -> bool,
    request: impl FnOnce(&mut A) -> bool,
) -> Option<(bool, T)> {
    if !front(&observe(app)) {
        return None;
    }
    let accepted = request(app);
    let confirmed = observe(app);
    front(&confirmed).then_some((accepted, confirmed))
}

/// Wait until `pid` is the active process by the adapter's own reading.
pub fn await_process(mut active: impl FnMut() -> bool) -> bool {
    desktop()
        .poll(Instant::now() + FRONT_TIMEOUT, FRONT_POLL, || {
            active().then_some(())
        })
        .is_some()
}

/// An unbroken run of observations of the exact window in front.
#[derive(Clone, Copy)]
struct Streak {
    since: Instant,
    focus_epoch: u64,
    /// A fresh, exact focus notice that every native source corroborates, and
    /// nothing else since. An absent, stale or pid-only one is none.
    corroborated: bool,
}

impl Streak {
    /// The run after one clean observation of `target`. It ends when the
    /// window loses any fact, and a new focus notice starts another one.
    fn after(
        run: Option<Self>,
        target: Window,
        before: DesktopSnapshot,
        view: DesktopSnapshot,
        front: Front,
        now: Instant,
    ) -> Option<Self> {
        let corroborated = front.unanimous
            && before.connected
            && view.connected
            && view.focus_epoch > before.epoch
            && view.epoch == view.focus_epoch
            && view.focus == Some(target)
            && view.menu.is_none();
        let focus_epoch = view.focus_epoch;
        let run = run.filter(|run| run.focus_epoch == focus_epoch);
        front.exact().then(|| Self {
            since: run.map_or(now, |run| run.since),
            focus_epoch,
            corroborated: corroborated && run.is_none_or(|run| run.corroborated),
        })
    }

    /// When an observation that continues the run proves the window stable.
    fn stable_at(self) -> Instant {
        self.since
            + if self.corroborated {
                FRONT_POLL
            } else {
                FRONT_STABLE
            }
    }
}

/// Observe `target` until it is verified front, or time runs out. `before` is
/// the desktop before the request. Answers the last observation and whether
/// it timed out. Blocking.
fn confirm_front<T>(
    target: Window,
    before: DesktopSnapshot,
    observe: impl FnMut() -> T,
    front: impl Fn(&T) -> Front,
) -> (T, bool) {
    confirm_front_with(
        target,
        before,
        Instant::now,
        || desktop().snapshot(),
        observe,
        front,
        |until, changed| {
            desktop()
                .until(until, |s| changed(s).then_some(()))
                .is_some()
        },
    )
}

fn confirm_front_with<T>(
    target: Window,
    before: DesktopSnapshot,
    now: impl Fn() -> Instant,
    snapshot: impl Fn() -> DesktopSnapshot,
    mut observe: impl FnMut() -> T,
    front: impl Fn(&T) -> Front,
    // Park until the predicate holds, which it reports, or the instant passes.
    mut park: impl FnMut(Instant, &dyn Fn(DesktopSnapshot) -> bool) -> bool,
) -> (T, bool) {
    let deadline = now() + FRONT_TIMEOUT;
    let mut streak: Option<Streak> = None;
    let (mut retried, mut waited) = (false, false);
    loop {
        let start = snapshot();
        let seen = observe();
        let view = snapshot();
        let current = now();
        let shown = front(&seen);
        // An event racing a multi-source read invalidates that sample.
        let raced = start.epoch != view.epoch;
        streak = match raced {
            true => None,
            false => Streak::after(streak, target, before, view, shown, current),
        };
        if streak.is_some_and(|run| current >= run.stable_at()) {
            return (seen, false);
        }
        if current < deadline {
            if !raced {
                let until = deadline.min(current + FRONT_POLL);
                park(until, &|s| s.epoch != view.epoch);
            }
            continue;
        }
        match streak {
            // A clean read already satisfied every fact (for example after a
            // single slow native read outlasted the timeout, or activation
            // landed inside the final stability window). Allow one confirming
            // read after the required stability interval instead of returning
            // a contradictory timed-out refusal.
            Some(run) if !waited => {
                waited = true;
                let disturbed = |s: DesktopSnapshot| {
                    s.focus_epoch != run.focus_epoch
                        || s.windows_epoch != view.windows_epoch
                        || s.menu != view.menu
                };
                if park(run.stable_at(), &disturbed) {
                    return (seen, true);
                }
            }
            // A read that already matched raced a structural event (such as
            // the activation notice itself) past the timeout. Take at most one
            // clean sample before failing.
            None if shown.exact() && !retried && !waited => retried = true,
            _ => return (seen, true),
        }
    }
}

#[cfg(test)]
mod app_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const TARGET: Window = Window { pid: 42, id: 7 };
    const EXACT: Front = Front {
        process_activated: true,
        focused: true,
        front_in_process: true,
        unanimous: true,
    };
    const ELSEWHERE: Front = Front {
        process_activated: false,
        focused: false,
        front_in_process: false,
        unanimous: false,
    };

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    struct Run(Option<Streak>);

    impl Run {
        /// Whether one more clean observation proves the window stable.
        fn sample(
            &mut self,
            target: Window,
            before: DesktopSnapshot,
            view: DesktopSnapshot,
            front: Front,
            now: Instant,
        ) -> bool {
            self.0 = Streak::after(self.0, target, before, view, front, now);
            self.0.is_some_and(|run| now >= run.stable_at())
        }
    }

    fn connected(epoch: u64, focus_epoch: u64) -> DesktopSnapshot {
        DesktopSnapshot {
            connected: true,
            epoch,
            focus_epoch,
            ..Default::default()
        }
    }

    #[test]
    fn activation_needs_a_fresh_exact_notice_and_two_consistent_native_reads_to_finish_early() {
        let t = Instant::now();
        let before = connected(10, 0);
        let fresh = DesktopSnapshot {
            focus: Some(TARGET),
            ..connected(11, 11)
        };
        let mut state = Run(None);
        assert!(!state.sample(TARGET, before, fresh, EXACT, t));
        assert!(state.sample(TARGET, before, fresh, EXACT, t + FRONT_POLL));
        let focused = |pid, id| DesktopSnapshot {
            focus: Some(Window { pid, id }),
            ..fresh
        };
        for view in [
            DesktopSnapshot {
                connected: false,
                ..fresh
            },
            DesktopSnapshot {
                focus_epoch: 10,
                epoch: 10,
                ..fresh
            },
            focused(42, 0),
            focused(42, 8),
            focused(43, 7),
            DesktopSnapshot { epoch: 12, ..fresh },
            DesktopSnapshot {
                menu: Some(TARGET),
                ..fresh
            },
        ] {
            let mut state = Run(None);
            assert!(!state.sample(TARGET, before, view, EXACT, t));
            assert!(!state.sample(TARGET, before, view, EXACT, t + FRONT_POLL));
            assert!(state.sample(TARGET, before, view, EXACT, t + FRONT_STABLE));
        }
        let partial = Front {
            unanimous: false,
            ..EXACT
        };
        let mut state = Run(None);
        assert!(!state.sample(TARGET, before, fresh, partial, t));
        assert!(!state.sample(TARGET, before, fresh, EXACT, t + FRONT_POLL));
        assert!(state.sample(TARGET, before, fresh, EXACT, t + FRONT_STABLE));
    }

    #[test]
    fn a_focus_bounce_restarts_activation_and_a_lone_deadline_match_is_partial() {
        let t = Instant::now();
        let before = connected(0, 0);
        let fresh = DesktopSnapshot {
            focus: Some(TARGET),
            ..connected(1, 1)
        };
        let bounce = DesktopSnapshot {
            focus: Some(TARGET),
            ..connected(3, 3)
        };
        let sibling = Front {
            focused: false,
            ..EXACT
        };
        let mut state = Run(None);
        assert!(!state.sample(TARGET, before, fresh, EXACT, t));
        assert!(!state.sample(TARGET, before, bounce, EXACT, t + FRONT_POLL));
        assert!(!state.sample(TARGET, before, bounce, sibling, t + FRONT_POLL * 2));
        assert!(!state.sample(TARGET, before, bounce, EXACT, t + FRONT_STABLE));
    }

    #[test]
    fn only_every_fact_together_activates() {
        assert!(EXACT.failing(false).is_empty());
        assert_eq!(EXACT.failing(true), ["stability_confirmed"]);
        for (partial, failing) in [
            (
                Front {
                    process_activated: false,
                    ..EXACT
                },
                "process_activated",
            ),
            (
                Front {
                    focused: false,
                    ..EXACT
                },
                "focused",
            ),
            (
                Front {
                    front_in_process: false,
                    ..EXACT
                },
                "front_in_process_on_display",
            ),
        ] {
            for timed_out in [false, true] {
                assert_eq!(partial.failing(timed_out), [failing]);
            }
        }
    }

    #[test]
    fn a_window_that_loses_the_front_during_the_requests_takes_the_full_path() {
        let requested = Cell::new(0);
        let already = |reads: [bool; 2]| {
            let mut reads = reads.into_iter();
            remains_front(
                &mut reads,
                |reads| reads.next().unwrap(),
                |front| *front,
                |_| {
                    requested.set(requested.get() + 1);
                    true
                },
            )
        };
        assert_eq!(already([true, true]), Some((true, true)));
        assert_eq!(already([true, false]), None);
        assert_eq!(requested.get(), 2);
        assert_eq!(already([false, true]), None);
        assert_eq!(requested.get(), 2, "not front: no early request");
    }

    /// A desktop on its own clock, where every native read takes `read`.
    struct Fake {
        started: Instant,
        clock: Cell<Instant>,
        epoch: Cell<u64>,
        read: Duration,
        reads: Cell<usize>,
        parks: Cell<usize>,
        /// The epoch a parked wait sees.
        disturbed: Option<u64>,
    }

    impl Fake {
        fn new(epoch: u64, read: u64) -> Self {
            let started = Instant::now();
            Self {
                started,
                clock: Cell::new(started),
                epoch: Cell::new(epoch),
                read: ms(read),
                reads: Cell::new(0),
                parks: Cell::new(0),
                disturbed: None,
            }
        }

        /// `observe` receives the number of the read and the time after it.
        fn confirm(
            &self,
            before: DesktopSnapshot,
            focus: Option<Window>,
            observe: impl Fn(usize, Duration) -> Front,
        ) -> (Front, bool) {
            let view = |epoch| DesktopSnapshot {
                focus,
                ..connected(epoch, epoch)
            };
            confirm_front_with(
                TARGET,
                before,
                || self.clock.get(),
                || view(self.epoch.get()),
                || {
                    self.reads.set(self.reads.get() + 1);
                    self.clock.set(self.clock.get() + self.read);
                    observe(
                        self.reads.get(),
                        self.clock.get().duration_since(self.started),
                    )
                },
                |front| *front,
                |until, changed| {
                    self.parks.set(self.parks.get() + 1);
                    self.clock.set(self.clock.get().max(until));
                    self.disturbed.is_some_and(|epoch| changed(view(epoch)))
                },
            )
        }
    }

    #[test]
    fn slow_matching_read_past_deadline_still_completes_one_confirming_read() {
        // Each native read takes longer than the timeout (1.2 s > 0.9 s).
        let fake = Fake::new(5, 1_200);
        let seen = fake.confirm(connected(4, 0), Some(TARGET), |_, _| EXACT);
        assert_eq!(seen, (EXACT, false));
        assert_eq!((fake.reads.get(), fake.parks.get()), (2, 1));
    }

    #[test]
    fn late_activation_within_stability_window_confirms_via_grace_and_rejects_bounce() {
        // Activation arrives at 860 ms (uncorroborated, needs 100 ms -> 960 ms) and holds.
        let before = connected(10, 10);
        let held =
            Fake::new(10, 10).confirm(
                before,
                None,
                |_, at| {
                    if at >= ms(860) {
                        EXACT
                    } else {
                        ELSEWHERE
                    }
                },
            );
        assert_eq!(held, (EXACT, false));

        // Same late activation, but focus bounces to another window before 960 ms: fails closed.
        let bounced = Fake::new(10, 10).confirm(before, None, |_, at| {
            if at >= ms(860) && at < ms(940) {
                EXACT
            } else {
                ELSEWHERE
            }
        });
        assert_eq!(bounced, (ELSEWHERE, true));

        // Focus epoch changes during the stability grace wait: aborts and fails closed.
        let fake = Fake {
            disturbed: Some(11),
            ..Fake::new(10, 1_000)
        };
        assert_eq!(fake.confirm(before, None, |_, _| EXACT), (EXACT, true));
        assert_eq!(fake.reads.get(), 1);
    }

    #[test]
    fn raced_slow_matching_read_retries_once_while_non_matching_stops_at_deadline() {
        // Read 1 matches but races epoch 1 -> 2 past deadline; read 2 is clean; read 3 confirms.
        let fake = Fake::new(1, 1_000);
        let recovered = fake.confirm(connected(1, 0), None, |read, _| {
            if read == 1 {
                fake.epoch.set(2);
            }
            EXACT
        });
        assert_eq!(recovered, (EXACT, false));
        assert_eq!(fake.reads.get(), 3);

        // Continuous epoch churn past deadline stops after the single retry and fails closed.
        let fake = Fake::new(1, 1_000);
        let churn = fake.confirm(connected(1, 0), None, |_, _| {
            fake.epoch.set(fake.epoch.get() + 1);
            EXACT
        });
        assert_eq!(churn, (EXACT, true));
        assert_eq!(fake.reads.get(), 2);

        // A slow non-matching read (wrong frontmost app) never gets extra reads past deadline.
        let fake = Fake::new(0, 1_000);
        let wrong = fake.confirm(DesktopSnapshot::default(), None, |_, _| ELSEWHERE);
        assert_eq!(wrong, (ELSEWHERE, true));
        assert_eq!(fake.reads.get(), 1);
    }
}

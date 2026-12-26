// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Moving the foreground, or making an app believe it has it. Adapters supply
//! the native steps and reads. What an observed fact means, how long it must
//! hold and who may act meanwhile is decided here.
//!
//! The one foreground transaction saves the focus, focuses the target and
//! reads it back, sends the input and gives the focus back. A direct host runs
//! it without any shared state: only [`Turn`], the wait for an exact front and
//! an app held active use the desktop's.

use super::machine::{unpoisoned, State};
use super::{desktop, DesktopMode, DesktopSnapshot, DesktopState, Dispatch, Window};
use crate::tool::DesktopLease;
use anyhow::{bail, Result};
use std::time::{Duration, Instant};

/// The one budget every cleanup gets once its action is over, even past
/// the action's deadline: held inputs are released first, then focus is
/// restored, all within this cap from the start of cleanup.
pub const CLEANUP_CAP: Duration = Duration::from_millis(500);
/// How long [`settled`] may take when the action allows it.
pub const SETTLE_CAP: Duration = Duration::from_secs(1);
/// The gap between two reads of a native fact that has no notification.
pub const POLL: Duration = Duration::from_millis(10);
const SETTLE_READS: usize = 5;
const SETTLE_INTERVAL: Duration = Duration::from_millis(30);

/// Read-only desktop operations share the loan's hard deadline. Native sends
/// also stop at their own action's deadline.
pub fn operation_deadline(cap: Duration) -> Instant {
    Dispatch::current().limit(Instant::now() + cap)
}

/// Registry workers already own the desktop lane. Standalone native calls
/// claim it here. A fresh focus check inside a running transaction borrows
/// the outer lease and cannot release it on behalf of the caller. `wait`
/// pauses between two attempts, or refuses once its action is over.
pub fn hold(
    outer: Option<&DesktopLease>,
    mut wait: impl FnMut() -> Result<()>,
) -> Result<DesktopLease> {
    if let Some(lease) = outer {
        return Ok(lease.clone());
    }
    let dispatch = Dispatch::current();
    loop {
        if let Some(lease) = dispatch.try_lease() {
            return Ok(lease);
        }
        wait()?;
    }
}

/// One thread's exclusive right to move the foreground, for adapters whose
/// callers do not all come through a registry worker. Two activations at once
/// restore each other's "previous" front window mid-flight, so the second one
/// never sees its own window focused. A nested call on the holding thread
/// passes through.
pub struct Turn {
    pub nested: bool,
}

impl Turn {
    /// Wait for the turn. Watchers armed before it, including the previous
    /// action's detached window watch, no longer undo an activation.
    pub fn take() -> Self {
        let desktop = desktop();
        desktop.note_activation();
        let me = Some(std::thread::current().id());
        let mut state = desktop.lock();
        let nested = state.turn == me;
        if !nested {
            let taken = |state: &mut State| state.turn.is_some();
            state = unpoisoned(desktop.changed.wait_while(state, taken));
            state.turn = me;
        }
        Self { nested }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if !self.nested {
            desktop().lock().turn = None;
            desktop().changed.notify_all();
        }
    }
}

/// Save the prior focus, focus the target and read it back, run `body`, then
/// restore the saved focus within [`CLEANUP_CAP`]. `save` returns `None` when
/// the target already has focus, which runs `body` with nothing to restore.
/// Once `focus` was asked, focus may have moved even when the adapter could
/// not confirm it, so the restore runs either way. One transaction runs at a
/// time: a worker whose call timed out still gives focus back late, and a
/// retry on the same window would read that window as the prior focus and
/// lose it to the late restore. A direct host takes no lease and never reads
/// a prior window. Its focus step gets no saved state.
pub fn transaction<A, S, T>(
    lease: impl FnOnce() -> Result<DesktopLease>,
    adapter: &mut A,
    save: impl FnOnce(&mut A) -> Result<Option<S>>,
    focus: impl FnOnce(&mut A, Option<&S>) -> Result<()>,
    body: impl FnOnce(Option<&DesktopLease>) -> Result<T>,
    restore: impl FnOnce(&mut A, S, Instant) -> Result<()>,
) -> Result<T> {
    if DesktopMode::foreground() {
        focus(adapter, None)?;
        return body(None);
    }
    let lease = lease()?;
    let Some(saved) = save(adapter)? else {
        return body(Some(&lease));
    };
    let result = focus(adapter, Some(&saved)).and_then(|()| body(Some(&lease)));
    let cleanup = Instant::now() + CLEANUP_CAP;
    match (result, restore(adapter, saved, cleanup)) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) => Err(error),
        // The body sent its input: say so, so the caller does not repeat it.
        (Ok(_), Err(error)) => {
            Err(error.context("the input was sent, but the prior focus could not be restored"))
        }
        (Err(error), Err(restore)) => {
            let note = format!("{error}; the prior focus also could not be restored: {restore:#}");
            Err(error.context(note))
        }
    }
}

/// Read `confirmed` back until it holds or `deadline` passes. The callback
/// receives the same absolute deadline for its own round trips. A window
/// system that accepts a request has not applied it: only the read-back says
/// it did.
pub fn confirm<E>(
    deadline: Instant,
    mut confirmed: impl FnMut(Instant) -> Result<bool, E>,
) -> Result<bool, E> {
    while Instant::now() < deadline {
        if confirmed(deadline)? {
            return Ok(Instant::now() < deadline);
        }
        std::thread::sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
    }
    Ok(false)
}

/// Read errors are inconclusive until the confirmation deadline. Only a
/// positive match of both PID and native window ID permits global input.
pub fn confirm_focus<T: PartialEq>(
    deadline: Instant,
    expected: T,
    read: impl Fn(Instant) -> Result<Option<T>>,
) -> bool {
    confirm(deadline, |deadline| {
        Ok::<_, ()>(read(deadline).is_ok_and(|seen| seen.as_ref() == Some(&expected)))
    })
    .unwrap_or(false)
}

/// Read `observe` until two consecutive reads agree on `key`, a few reads a
/// fixed interval apart. Callbacks receive `deadline` and must bound their
/// round trips by it; late results refuse with `unsettled`. Agreeing reads do
/// not prove an animation finished.
pub fn settled<T, K: PartialEq, E>(
    deadline: Instant,
    mut observe: impl FnMut(Instant) -> Result<T, E>,
    key: impl Fn(&T) -> K,
    unsettled: impl FnOnce() -> E,
) -> Result<T, E> {
    if Instant::now() >= deadline {
        return Err(unsettled());
    }
    let mut last = observe(deadline)?;
    for _ in 1..SETTLE_READS {
        if Instant::now() + SETTLE_INTERVAL > deadline {
            break;
        }
        std::thread::sleep(SETTLE_INTERVAL);
        if Instant::now() >= deadline {
            break;
        }
        let next = observe(deadline)?;
        if Instant::now() < deadline && key(&next) == key(&last) {
            return Ok(next);
        }
        last = next;
    }
    Err(unsettled())
}

/// Require an exact observed identity. A missing or mismatched one refuses;
/// focus or geometry cannot substitute for ownership.
pub fn identity<T: PartialEq>(expected: &T, observed: Option<&T>) -> Result<()> {
    if observed != Some(expected) {
        bail!("foreground_unavailable: the exact target identity was not observed");
    }
    Ok(())
}

/// The focus a restore leaves alone: focus that moved during the operation
/// to something that is neither the target nor the saved prior is the
/// user's newer choice. Returns that choice; `None` means restore.
pub fn newer_choice<T: PartialEq>(
    current: Option<T>,
    target: Option<T>,
    prior: Option<T>,
) -> Option<T> {
    current.filter(|current| Some(current) != target.as_ref() && Some(current) != prior.as_ref())
}

/// What an adapter observed about one point of window-coordinate input
/// against the target window's current geometry.
pub struct Point {
    /// The window still has the geometry the point was computed on. This is a
    /// snapshot check: it cannot see a move away and back between two reads.
    pub fresh: bool,
    /// The point lies on the window.
    pub on_window: bool,
    /// The output shows the window at the point.
    pub shown: bool,
    /// No other window may be above the window at the point.
    pub unobscured: bool,
}

/// Why a point of window-coordinate input is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Miss {
    Stale,
    OffWindow,
    Hidden,
    Obscured,
}

/// Whether a point reaches the target window: it must have been computed on
/// the window's current geometry, lie on the window, be shown, and not be
/// possibly covered by another window. The first fact that fails, in that
/// order, is the refusal.
pub fn reach(point: &Point) -> Result<(), Miss> {
    match point {
        Point { fresh: false, .. } => Err(Miss::Stale),
        Point {
            on_window: false, ..
        } => Err(Miss::OffWindow),
        Point { shown: false, .. } => Err(Miss::Hidden),
        Point {
            unobscured: false, ..
        } => Err(Miss::Obscured),
        _ => Ok(()),
    }
}

/// Where the input focus was after the body ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusAfter {
    /// Inside the target toplevel.
    Target,
    /// Inside another toplevel owned by the same process (a dialog opened or
    /// closed, a new document window, ...).
    SamePid,
    /// Somewhere else entirely.
    Elsewhere,
    /// Could not be determined before the post-check deadline.
    Unknown,
}

impl FocusAfter {
    /// Judge from where the focused window sits: inside the target, inside
    /// another window of the target process, or owned by the target's pid.
    /// The pid was read before the body, so a body that closed the target
    /// (Escape on a dialog, alt+F4, a popup item click) still compares.
    /// Unknown owners are elsewhere.
    pub fn of(
        in_target: bool,
        in_target_process_window: bool,
        target_pid: Option<u32>,
        focused_pid: Option<u32>,
    ) -> Self {
        match (target_pid, focused_pid) {
            _ if in_target => Self::Target,
            _ if in_target_process_window => Self::SamePid,
            (Some(target), Some(focused)) if target == focused => Self::SamePid,
            _ => Self::Elsewhere,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Target => "target",
            Self::SamePid => "same_pid",
            Self::Elsewhere => "elsewhere",
            Self::Unknown => "unknown",
        }
    }
}

// ── When a turn of input gives the front back ────────────────────────────────
//
// Input the target thread has not read yet is read by whichever window is
// foreground at that moment (#4477), so restoring the previous window early
// hands it the unread tail. A late keystroke in the user's window cannot be
// undone; a target left in front costs one click. The rule is modelled in
// `.cursor/skills/formally-verify-cua-driver/models/windows_typing.tla`.

/// How a foreground input turn ended, by what is known about inserted input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypingTurn {
    /// Nothing was inserted.
    NotSent,
    /// The target thread read every inserted event.
    Drained,
    /// Inserted without a queue attachment, so the read cannot be observed;
    /// a short fixed settle stands in for the drain.
    Settled,
    /// Inserted events may still be unread: a stalled unit, a short
    /// `SendInput`, or a final drain that timed out.
    Undrained,
    /// Another window took the foreground between text units.
    Lost,
}

/// Whether to give the previous foreground back. Never while inserted input
/// may be unread, and never from a window that took the foreground itself.
pub fn restores_previous(turn: TypingTurn) -> bool {
    match turn {
        TypingTurn::NotSent | TypingTurn::Drained | TypingTurn::Settled => true,
        TypingTurn::Undrained | TypingTurn::Lost => false,
    }
}

/// A failed turn that did not give the previous foreground back. Callers
/// report `foreground_restored: false`.
#[derive(Debug, thiserror::Error)]
#[error("{error} Focus was not restored: {}", reason(*.turn))]
pub struct ForegroundNotRestored {
    pub error: anyhow::Error,
    pub turn: TypingTurn,
}

fn reason(turn: TypingTurn) -> &'static str {
    if turn == TypingTurn::Lost {
        "another window took the foreground during the call, and the driver does not take \
         it back."
    } else {
        "the target window stays in front so input it has not read yet cannot reach the \
         previously foreground window. Bring that window back once the target settles."
    }
}

// ── Whether an exact window came to the front ────────────────────────────────
//
// An accepted native request is only a receipt, so two independent
// observations must agree before a window counts as front.
// `crates/cua-driver/models/activation.tla` models [`Streak`].

pub const FRONT_TIMEOUT: Duration = Duration::from_millis(900);
const FRONT_POLL: Duration = Duration::from_millis(20);
const FRONT_STABLE: Duration = Duration::from_millis(100);

/// What one native observation shows about the window asked to the front.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Front {
    /// Its process is the active one.
    pub process_activated: bool,
    /// The exact window has the keyboard focus.
    pub focused: bool,
    /// It is visible and first among its process's windows on its display.
    pub front_in_process: bool,
    /// Every native source of the front process and window names it. Only
    /// this can shorten the stability window.
    pub unanimous: bool,
}

/// What the request and the observation after it add up to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Activated,
    Partial,
    Failed,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Activated => "activated",
            Self::Partial => "partial",
            Self::Failed => "failed",
        }
    }
}

impl Front {
    /// Every fact that makes the exact window front holds.
    pub fn exact(self) -> bool {
        self.process_activated && self.focused && self.front_in_process
    }

    pub fn outcome(self, request_accepted: bool, timed_out: bool) -> Outcome {
        if self.exact() && !timed_out {
            Outcome::Activated
        } else if request_accepted
            || self.process_activated
            || self.focused
            || self.front_in_process
        {
            Outcome::Partial
        } else {
            Outcome::Failed
        }
    }

    /// Which facts kept the window from being verified.
    pub fn failing(self, timed_out: bool) -> Vec<&'static str> {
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
pub fn remains_front<T>(
    mut observe: impl FnMut() -> T,
    front: impl Fn(&T) -> bool,
    request: impl FnOnce() -> bool,
) -> Option<(bool, T)> {
    if !front(&observe()) {
        return None;
    }
    let accepted = request();
    let confirmed = observe();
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
pub fn confirm_front<T>(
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

// ── An app that believes it is active ────────────────────────────────────────

/// How long the activated state outlives the last action of a burst. A
/// sequence of clicks and keys within this window shares one activation; the
/// deactivation goes out once the target has been idle this long.
const IDLE_DEACTIVATE: Duration = Duration::from_millis(1500);
/// How long to wait for the app to report the activation.
const ACTIVATION_CONFIRM: Duration = Duration::from_millis(400);
/// How long an acquirer waits for another app's actions or another
/// acquirer's confirmation before refusing.
const ACQUIRE_WAIT: Duration = Duration::from_secs(10);

/// The window system's side of an activation.
pub trait AppActivation: Sync {
    /// Tell `pid` alone, through `window_id`, that it is active or no longer is.
    fn post(&self, pid: i32, window_id: u32, active: bool);
    /// Whether `pid` reports itself active.
    fn confirmed(&self, pid: i32) -> bool;
}

/// Why an app is not held active. No input may be sent then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotActivated {
    /// Another app's actions did not finish in time.
    Busy,
    /// The app never reported itself active.
    Unconfirmed,
}

/// The one app held active across the actions of a burst, while the user's app
/// stays in front. Only one at a time, so no app is left believing it is active.
#[derive(Clone, Copy)]
pub(super) struct HeldApp {
    pid: i32,
    window_id: u32,
    /// It reported itself active, and no deactivation is on its way. Without
    /// this nobody may send it input or activate any app, or a late event
    /// would undo the new state.
    settled: bool,
    holders: usize,
    /// When the last holder let go.
    idle: Option<Instant>,
}

/// Holds its app active for the duration of one action. When the last holder
/// drops, the deactivation goes out after [`IDLE_DEACTIVATE`] unless another
/// action joins first.
pub struct ActivationLease {
    desktop: &'static DesktopState,
    native: &'static dyn AppActivation,
}

impl DesktopState {
    /// Activate `pid` through `window_id`, or join its confirmed activation.
    pub fn hold_active(
        &'static self,
        native: &'static dyn AppActivation,
        pid: i32,
        window_id: u32,
    ) -> Result<ActivationLease, NotActivated> {
        let lease = || ActivationLease {
            desktop: self,
            native,
        };
        let busy = |state: &mut State| {
            let held = state.held_app;
            held.is_some_and(|app| !app.settled || (app.pid != pid && app.holders > 0))
        };
        let wait = self
            .changed
            .wait_timeout_while(self.lock(), ACQUIRE_WAIT, busy);
        let (mut state, wait) = unpoisoned(wait);
        if wait.timed_out() {
            return Err(NotActivated::Busy);
        }
        if let Some(app) = state.held_app.as_mut().filter(|app| app.pid == pid) {
            app.holders += 1;
            app.idle = None;
            return Ok(lease());
        }
        let previous = state.held_app.replace(HeldApp {
            pid,
            window_id,
            settled: false,
            holders: 1,
            idle: None,
        });
        drop(state);
        // Unsettled, so no other acquirer posts anything until this one
        // finishes: the old app's deactivation and this activation go out in
        // order.
        if let Some(app) = previous {
            native.post(app.pid, app.window_id, false);
        }
        native.post(pid, window_id, true);
        let deadline = Dispatch::current().limit(Instant::now() + ACTIVATION_CONFIRM);
        if !self.confirm(deadline, || native.confirmed(pid)) {
            self.deactivate(native, pid, window_id);
            return Err(NotActivated::Unconfirmed);
        }
        if let Some(app) = &mut self.lock().held_app {
            app.settled = true;
        }
        self.changed.notify_all();
        Ok(lease())
    }

    /// Post the deactivation, then let the next app be activated.
    fn deactivate(&self, native: &dyn AppActivation, pid: i32, window_id: u32) {
        native.post(pid, window_id, false);
        self.lock().held_app = None;
        self.changed.notify_all();
    }

    /// Deactivate the held app unless an action used it after `idle`.
    fn expire_active(&self, native: &dyn AppActivation, idle: Instant) {
        let mut state = self.lock();
        let held = state.held_app.as_mut();
        if let Some(app) = held.filter(|app| app.settled && app.idle == Some(idle)) {
            app.settled = false;
            let HeldApp { pid, window_id, .. } = *app;
            drop(state);
            self.deactivate(native, pid, window_id);
        }
    }
}

impl Drop for ActivationLease {
    fn drop(&mut self) {
        let Self { desktop, native } = *self;
        let mut state = desktop.lock();
        let app = state.held_app.as_mut().expect("a held app stays active");
        app.holders -= 1;
        let idle = (app.holders == 0).then(Instant::now);
        app.idle = idle;
        drop(state);
        desktop.changed.notify_all();
        if let Some(idle) = idle {
            std::thread::spawn(move || {
                std::thread::sleep(IDLE_DEACTIVATE);
                desktop.expire_active(native, idle);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::Mutex;

    fn in_a_second() -> Instant {
        Instant::now() + Duration::from_secs(1)
    }

    /// A lane of its own, so these tests do not wait on the process's.
    fn lane() -> Result<DesktopLease> {
        hold(None, || {
            std::thread::sleep(POLL);
            Ok(())
        })
    }

    #[test]
    fn confirm_reads_back_until_it_holds_and_never_starts_past_the_deadline() {
        let mut reads = 0;
        let deadline = in_a_second();
        let held = confirm(deadline, |received| {
            assert_eq!(received, deadline);
            reads += 1;
            Ok::<_, ()>(reads == 3)
        });
        assert_eq!((held, reads), (Ok(true), 3));
        let mut reads = 0;
        let expired = confirm(Instant::now(), |_| {
            reads += 1;
            Ok::<_, ()>(false)
        });
        assert_eq!((expired, reads), (Ok(false), 0));
        assert_eq!(
            confirm(in_a_second(), |_| Err::<bool, _>("unknown")),
            Err("unknown")
        );
    }

    #[test]
    fn a_late_focus_read_back_does_not_confirm_delivery() {
        let deadline = Instant::now() + Duration::from_millis(10);
        assert_eq!(
            confirm(deadline, |received| {
                assert_eq!(received, deadline);
                std::thread::sleep(Duration::from_millis(20));
                Ok::<_, ()>(true)
            }),
            Ok(false)
        );
    }

    #[test]
    fn only_the_exact_window_confirms_focus_and_a_failed_read_is_asked_again() {
        let reads = std::cell::Cell::new(0);
        assert!(confirm_focus(in_a_second(), (7, 1), |_| {
            reads.set(reads.get() + 1);
            match reads.get() {
                1 => bail!("busy"),
                2 => Ok(Some((7, 2))),
                3 => Ok(None),
                _ => Ok(Some((7, 1))),
            }
        }));
        assert_eq!(reads.get(), 4);
        let soon = Instant::now() + Duration::from_millis(15);
        assert!(!confirm_focus(soon, (7, 1), |_| Ok(Some((8, 1)))));
    }

    #[test]
    fn settle_returns_the_first_of_two_agreeing_reads_within_the_deadline() {
        let mut reads = 0;
        let mut observe = |_| {
            reads += 1;
            Ok::<_, &str>(reads.min(2))
        };
        let settling = settled(in_a_second(), &mut observe, |read| *read, || "unsettled");
        assert_eq!(settling, Ok(2));

        let mut reads = 0;
        let mut observe = |_| {
            reads += 1;
            Ok::<_, &str>(reads)
        };
        let expired = settled(Instant::now(), &mut observe, |read| *read, || "unsettled");
        assert_eq!(expired, Err("unsettled"));
        let moving = settled(in_a_second(), &mut observe, |read| *read, || "unsettled");
        assert_eq!((moving, reads), (Err("unsettled"), SETTLE_READS));
    }

    #[tokio::test]
    async fn a_direct_host_neither_saves_nor_restores() {
        DesktopMode::Foreground
            .scope(async {
                let mut focused = false;
                let sent = transaction(
                    || panic!("took the lane"),
                    &mut focused,
                    |_| -> Result<Option<()>> { panic!("read prior focus") },
                    |focused, saved| {
                        assert!(saved.is_none());
                        *focused = true;
                        Ok(())
                    },
                    |lease| {
                        assert!(lease.is_none());
                        Ok("sent")
                    },
                    |_, _, _| panic!("restored focus"),
                );
                assert!(focused);
                assert_eq!(sent.unwrap(), "sent");
                assert!(Dispatch::current().focus_guard().is_none());
            })
            .await;
    }

    /// The steps a transaction ran and what it answered.
    fn run(saved: Option<&str>, focus: bool, body: bool, restore: bool) -> (Vec<String>, String) {
        let mut steps = Vec::new();
        let ran = std::cell::Cell::new(false);
        let answer = transaction(
            lane,
            &mut steps,
            |steps| {
                steps.push("save".to_owned());
                Ok(saved)
            },
            |steps, _| {
                steps.push("focus".to_owned());
                anyhow::ensure!(focus, "not focused");
                Ok(())
            },
            |lease| {
                assert!(lease.is_some());
                ran.set(true);
                anyhow::ensure!(body, "not sent");
                Ok("sent")
            },
            |steps, prior, cleanup| {
                assert!(cleanup > Instant::now());
                steps.push(format!("restore {prior}"));
                anyhow::ensure!(restore, "gone");
                Ok(())
            },
        );
        if ran.get() {
            steps.push("body ran".to_owned());
        }
        let answer = answer.map_or_else(|error| error.to_string(), str::to_owned);
        (steps, answer)
    }

    #[test]
    fn a_transaction_restores_whenever_focus_may_have_moved() {
        assert_eq!(
            run(None, true, true, true),
            (vec!["save".into(), "body ran".into()], "sent".into())
        );
        let moved = |ran: bool| {
            let mut steps = vec!["save".to_owned(), "focus".into(), "restore prior".into()];
            steps.extend(ran.then(|| "body ran".to_owned()));
            steps
        };
        let prior = Some("prior");
        assert_eq!(run(prior, true, true, true), (moved(true), "sent".into()));
        assert_eq!(
            run(prior, false, true, true),
            (moved(false), "not focused".into())
        );
        assert_eq!(
            run(prior, true, true, false),
            (
                moved(true),
                "the input was sent, but the prior focus could not be restored".into()
            )
        );
        assert_eq!(
            run(prior, true, false, false),
            (
                moved(true),
                "not sent; the prior focus also could not be restored: gone".into()
            )
        );
    }

    #[test]
    fn a_nested_transaction_borrows_the_outer_lease_and_only_the_outer_one_frees_it() {
        let outer = lane().unwrap();
        drop(hold(Some(&outer), || panic!("waited for its own lane")).unwrap());
        let (entered, entered_rx) = std::sync::mpsc::channel();
        let other = std::thread::spawn(move || {
            let held = lane();
            entered.send(held.is_ok()).unwrap();
        });
        assert!(entered_rx.recv_timeout(Duration::from_millis(100)).is_err());
        drop(outer);
        assert!(entered_rx.recv_timeout(Duration::from_secs(3)).unwrap());
        other.join().unwrap();
    }

    #[test]
    fn a_wait_for_the_lane_ends_with_its_action() {
        let _outer = lane().unwrap();
        let waited = std::thread::spawn(|| hold(None, || bail!("the call ran out of time")))
            .join()
            .unwrap();
        assert_eq!(
            waited.err().unwrap().to_string(),
            "the call ran out of time"
        );
    }

    #[test]
    fn focus_after_prefers_the_target_then_its_process_and_never_guesses_an_owner() {
        use FocusAfter::{Elsewhere, SamePid, Target};
        assert_eq!(FocusAfter::of(true, false, None, None), Target);
        assert_eq!(FocusAfter::of(false, true, None, None), SamePid);
        assert_eq!(FocusAfter::of(false, false, Some(7), Some(7)), SamePid);
        for (target, focused) in [(Some(7), Some(8)), (Some(7), None), (None, Some(7))] {
            assert_eq!(FocusAfter::of(false, false, target, focused), Elsewhere);
        }
    }

    #[test]
    fn a_restore_leaves_focus_only_on_a_third_choice() {
        assert_eq!(newer_choice(Some(3), Some(1), Some(2)), Some(3));
        assert_eq!(newer_choice(Some(1), Some(1), Some(2)), None);
        assert_eq!(newer_choice(Some(2), Some(1), Some(2)), None);
        assert_eq!(newer_choice(None, Some(1), Some(2)), None);
        assert_eq!(newer_choice(Some(3), None, None), Some(3));
    }

    #[test]
    fn a_point_reaches_the_window_only_when_every_fact_holds_and_the_first_failure_refuses() {
        let point = |fresh, on_window, shown, unobscured| Point {
            fresh,
            on_window,
            shown,
            unobscured,
        };
        assert_eq!(reach(&point(true, true, true, true)), Ok(()));
        assert_eq!(reach(&point(false, false, false, false)), Err(Miss::Stale));
        assert_eq!(
            reach(&point(true, false, false, false)),
            Err(Miss::OffWindow)
        );
        assert_eq!(reach(&point(true, true, false, false)), Err(Miss::Hidden));
        assert_eq!(reach(&point(true, true, true, false)), Err(Miss::Obscured));
    }

    #[test]
    fn identity_requires_both_the_process_and_window() {
        let target = (107, 7);
        identity(&target, Some(&target)).unwrap();
        for observed in [Some((108, 7)), Some((107, 8)), None] {
            assert!(identity(&target, observed.as_ref())
                .unwrap_err()
                .to_string()
                .starts_with("foreground_unavailable:"));
        }
    }

    #[test]
    fn foreground_turns_serialize_across_threads_and_nest_on_one() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let inside = std::sync::Arc::new(AtomicUsize::new(0));
        let max_inside = std::sync::Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let inside = inside.clone();
                let max_inside = max_inside.clone();
                std::thread::spawn(move || {
                    let _turn = Turn::take();
                    // A nested helper on the holding thread must not deadlock.
                    let _nested = Turn::take();
                    let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                    max_inside.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(5));
                    inside.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(max_inside.load(Ordering::SeqCst), 1);
    }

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
        assert_eq!(EXACT.outcome(true, true), Outcome::Partial);
    }

    #[test]
    fn only_every_fact_together_activates_and_nothing_at_all_fails() {
        assert_eq!(EXACT.outcome(false, false), Outcome::Activated);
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
                assert_eq!(partial.outcome(false, timed_out), Outcome::Partial);
                assert_eq!(partial.failing(timed_out), [failing]);
            }
        }
        assert_eq!(ELSEWHERE.outcome(true, true), Outcome::Partial);
        assert_eq!(ELSEWHERE.outcome(false, true), Outcome::Failed);
    }

    #[test]
    fn a_window_that_loses_the_front_during_the_requests_takes_the_full_path() {
        let requested = Cell::new(0);
        let already = |reads: [bool; 2]| {
            let mut reads = reads.into_iter();
            remains_front(
                || reads.next().unwrap(),
                |front| *front,
                || {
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

    const APP: i32 = -7;
    const OTHER: i32 = -9;
    const DEAF: i32 = -11;

    /// Apps that report whatever they were last told, except [`DEAF`].
    #[derive(Default)]
    struct Apps {
        posts: Mutex<Vec<(i32, u32, bool)>>,
    }

    impl Apps {
        fn posts(&self) -> Vec<(i32, u32, bool)> {
            self.posts.lock().unwrap().clone()
        }
    }

    impl AppActivation for Apps {
        fn post(&self, pid: i32, window_id: u32, active: bool) {
            self.posts.lock().unwrap().push((pid, window_id, active));
        }

        fn confirmed(&self, pid: i32) -> bool {
            let last = self.posts().into_iter().rfind(|post| post.0 == pid);
            pid != DEAF && last.is_some_and(|post| post.2)
        }
    }

    fn apps() -> (&'static Apps, &'static DesktopState) {
        (Box::leak(Box::default()), Box::leak(Box::default()))
    }

    /// When the last holder let go.
    fn idle_since(desktop: &DesktopState) -> Instant {
        let held = desktop.lock().held_app.expect("an app is held");
        held.idle.expect("nobody uses it")
    }

    /// Acquire on a thread of its own, and answer once that thread is done.
    fn acquiring(
        apps: &'static Apps,
        desktop: &'static DesktopState,
        pid: i32,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || drop(desktop.hold_active(apps, pid, 2).unwrap()))
    }

    /// Long enough for a waiting thread to act wrongly.
    fn a_moment() {
        std::thread::sleep(ms(50));
    }

    #[test]
    fn nobody_acts_while_an_activation_or_a_deactivation_is_unsettled() {
        for pid in [APP, OTHER] {
            let (apps, desktop) = apps();
            desktop.lock().held_app = Some(HeldApp {
                pid: APP,
                window_id: 1,
                settled: false,
                holders: 1,
                idle: None,
            });
            let next = acquiring(apps, desktop, pid);
            a_moment();
            assert!(!next.is_finished() && apps.posts().is_empty());
            // The deactivation went out: anybody may activate again.
            desktop.lock().held_app = None;
            desktop.changed.notify_all();
            next.join().unwrap();
            assert_eq!(apps.posts(), [(pid, 2, true)]);
        }
    }

    #[test]
    fn another_app_waits_while_actions_are_in_flight() {
        let (apps, desktop) = apps();
        let action = desktop.hold_active(apps, APP, 1).unwrap();
        let next = acquiring(apps, desktop, OTHER);
        a_moment();
        assert!(!next.is_finished());
        assert_eq!(apps.posts(), [(APP, 1, true)]);
        drop(action);
        next.join().unwrap();
        assert_eq!(apps.posts()[1..], [(APP, 1, false), (OTHER, 2, true)]);
    }

    #[test]
    fn a_burst_shares_one_activation_until_it_goes_quiet() {
        let (apps, desktop) = apps();
        let first = desktop.hold_active(apps, APP, 1).unwrap();
        let second = desktop.hold_active(apps, APP, 1).unwrap();
        drop(first);
        drop(second);
        let idle = idle_since(desktop);
        // An action that joins before the timer fires keeps the app active.
        let third = desktop.hold_active(apps, APP, 1).unwrap();
        desktop.expire_active(apps, idle);
        assert_eq!(apps.posts(), [(APP, 1, true)]);
        drop(third);
        desktop.expire_active(apps, idle);
        assert_eq!(apps.posts().len(), 1, "a later action used it");
        desktop.expire_active(apps, idle_since(desktop));
        assert_eq!(apps.posts(), [(APP, 1, true), (APP, 1, false)]);
        assert!(desktop.lock().held_app.is_none());
    }

    #[test]
    fn the_next_app_takes_over_after_the_first_ones_deactivation() {
        let (apps, desktop) = apps();
        drop(desktop.hold_active(apps, APP, 1).unwrap());
        let _other = desktop.hold_active(apps, OTHER, 2).unwrap();
        assert_eq!(
            apps.posts(),
            [(APP, 1, true), (APP, 1, false), (OTHER, 2, true)]
        );
    }

    #[test]
    fn an_app_that_never_reports_itself_active_is_deactivated_and_refused() {
        let (apps, desktop) = apps();
        let refused = desktop.hold_active(apps, DEAF, 3).err();
        assert_eq!(refused, Some(NotActivated::Unconfirmed));
        assert_eq!(apps.posts(), [(DEAF, 3, true), (DEAF, 3, false)]);
        assert!(desktop.hold_active(apps, APP, 1).is_ok(), "free again");
    }
}

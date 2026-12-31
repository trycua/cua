// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Keep the user's key window while the driver acts on an app behind it. Any
//! macOS process can take key focus or activate itself.
//!
//! A background target can disturb the user in three ways, and no client can
//! forbid any of them. It can take key focus for a menu, so the user's typing
//! stops landing in their window. It can raise its window over theirs, which
//! opening that menu also does. And it can make itself the active app. The
//! guard undoes each one within a frame or two, unless the user or the driver
//! asked for it ([`UndoWatch`]).
//!
//! **Thefts.** While a target is guarded, a listener on the user's app is
//! told when that app lost key focus. If the target took it, the notice is
//! swallowed, so the user's window never resigns, and the theft is released
//! once the menu is on screen: the menu stays open and is still operable
//! through accessibility. Released earlier, the menu's window group would be
//! ordered to the front, over the user's window.
//!
//! Theft ids come from one session-wide counter that only the thief learns.
//! The guard finds the target's id only after the listener reported the
//! theft: it takes and releases key focus itself, which draws the next id,
//! and then releases the newest live theft below that. By then the target's
//! menu holds the keyboard already, so the round trip costs the user nothing.
//! Arming the guard never moves key focus: a user's keystroke that arrived in
//! that instant would go to the driver and be lost.
//!
//! The driver's own theft would tell the target, whose menu is open, that it
//! lost key focus, and end the menu. So each guarded target has a listener
//! too, which swallows the notices whose thief is the driver itself, but only
//! during a lookup: at any other time the app must see them, or its menu items
//! validate against a stale key window.

use super::undo::{OrderWatch, SuppressionLease};
use super::{focus_state, FocusState};
use cua_driver_core::desktop_state::{
    desktop, spawn_blocking, DesktopMode, DesktopState, Event, UndoWatch, Undone, Window,
};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How long a guarded target's listener hides the driver's own theft after an
/// id lookup starts. Outside that window the notice passes: the target may be
/// the frontmost app by then, and dropping a key-focus change there leaves it
/// with a stale key window.
const LOOKUP_WINDOW: Duration = Duration::from_millis(500);
/// Older ids tried after the newest one when another app stole in between.
const ID_SLACK: i32 = 3;
/// Longest wait for the thief's menu window before releasing the theft.
const MENU_WAIT: Duration = Duration::from_millis(150);
const MENU_POLL: Duration = Duration::from_millis(5);
/// Late activations by the target still answer the action this long after it.
const ACTIVATION_TAIL: Duration = Duration::from_millis(50);
/// Number of recent activation notices retained for [`KeyFocus::saw_activation_since`].
const RECENT_ACTIVATIONS_CAP: usize = 256;

/// One window on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StackedWindow {
    pub pid: i32,
    pub id: u32,
    /// An ordinary window with a visible area, not a menu, a panel level or a
    /// helper window.
    pub ordinary: bool,
}

/// Every window on screen, front to back, at one moment. An action that has
/// read it already hands it on, so the checks before one input share a single
/// read. It is stale after anything that sleeps, activates or sends input.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowStack(pub Vec<StackedWindow>);

impl WindowStack {
    /// Whether an ordinary window of `target` sits above every one of `front`.
    pub fn raised(&self, target: i32, front: i32) -> bool {
        let top = |pid: i32| self.0.iter().position(|w| w.pid == pid && w.ordinary);
        matches!((top(target), top(front)), (Some(t), Some(f)) if t < f)
    }

    /// Ordinary windows in front of the bottommost ordinary window of
    /// `target`, front to back. Includes other ordinary windows of `target`
    /// above it, so raising the prefix back to front restores that order.
    /// Empty when `target` has no ordinary window.
    pub fn covering(&self, target: i32) -> Vec<StackedWindow> {
        let Some(bottom) = self.0.iter().rposition(|w| w.pid == target && w.ordinary) else {
            return Vec::new();
        };
        self.0[..bottom]
            .iter()
            .copied()
            .filter(|w| w.ordinary)
            .collect()
    }

    /// The order once the windows of `covering` that are on screen are raised
    /// again, back to front.
    pub fn restored(self, covering: &[StackedWindow]) -> Self {
        let ordinary = self.0.iter().filter(|w| w.ordinary);
        if ordinary.take(covering.len()).eq(covering) {
            return self;
        }
        let raised = covering.iter().filter(|w| self.0.contains(w));
        let others = self.0.iter().filter(|w| !covering.contains(w));
        Self(raised.chain(others).copied().collect())
    }

    /// Whether a window of `target` now sits above another app's window that
    /// covered it when `covering` was read. A window of `target` that is not in
    /// `covering` was below all of it, or is new.
    pub fn displaced(&self, target: i32, covering: &[StackedWindow]) -> bool {
        // How much of `covering` was above the target's windows met so far.
        let mut above = 0;
        self.0.iter().filter(|w| w.ordinary).any(|w| {
            let rest = covering.iter().position(|c| c.pid == w.pid && c.id == w.id);
            if w.pid == target {
                above = above.max(rest.unwrap_or(covering.len()));
                return false;
            }
            rest.is_some_and(|rest| rest < above)
        })
    }

    /// Whether another app's ordinary window sits above `window` of `pid`.
    pub fn covered(&self, pid: i32, window: u32) -> bool {
        let target = |w: &StackedWindow| w.id == window && w.pid == pid;
        self.0.iter().position(target).is_some_and(|target| {
            let above = &self.0[..target];
            above.iter().any(|w| w.pid != pid && w.ordinary)
        })
    }
}

/// What the guard asks of the window server. Each method is one native read
/// or request; what follows from it is decided here.
pub trait KeyFocusNative: Sync {
    /// The native guard can work here, and is not turned off.
    fn available(&self) -> bool;
    /// Report every app activation to [`KeyFocus::activated`] from now on.
    fn observe(&self);
    /// Report key-focus losses of `pid` to [`KeyFocus::lost`], from a listener
    /// that lives as long as [`KeyFocus::keep_listener`] says.
    fn listen(&self, pid: i32) -> bool;

    /// The app in front, as the desktop shell reports it.
    fn frontmost(&self) -> Option<i32>;
    /// The window server's front process. It knows of an activation long
    /// before [`Self::frontmost`] does.
    fn front_process(&self) -> Option<i32>;
    /// The process that holds key focus.
    fn key_holder(&self) -> Option<i32>;
    /// The window of `pid` that is key, or would be.
    fn key_window(&self, pid: i32) -> Option<u32>;
    /// Every window on screen, in every layer.
    fn stack(&self) -> WindowStack;
    fn menu_shown(&self, pid: i32) -> bool;
    /// The user clicked or changed a modifier on the real hardware just now,
    /// so an app switch may be theirs.
    fn user_switched(&self) -> bool;

    /// Make `window` of `pid` frontmost and key.
    fn return_key(&self, pid: i32, window: u32) -> bool;
    /// Ask for `pid` to be activated, a request the system may ignore.
    fn activate(&self, pid: i32, all_windows: bool) -> bool;
    /// Let `pid` raise its own focused window, without an activation or a key
    /// change.
    fn raise(&self, pid: i32) -> bool;
    /// Raise one window of `pid` in the window order without activating the
    /// app or changing its key or main window.
    fn raise_window(&self, pid: i32, window: u32) -> bool;
    /// The user's window went back over the target's.
    fn reordered(&self) {}

    /// Take key focus on the driver's own connection and return the theft id.
    fn steal(&self) -> Option<i32>;
    /// Release a theft by id, whoever made it. Whether it was live.
    fn release(&self, theft: i32) -> bool;
}

/// What the guard remembers between actions.
#[derive(Default)]
pub(super) struct Keys {
    /// Processes and the native handles of the listeners on them. One sits on
    /// the app that holds key focus and on each guarded target; its own thread
    /// removes it once neither applies (see [`KeyFocus::keep_listener`]).
    listeners: Vec<(i32, usize)>,
    /// The app that held key focus when a target was last guarded.
    front: Option<i32>,
    /// End of the window in which listeners drop the driver's own theft.
    lookup_until: Option<Instant>,
    undone: Undone,
    /// Monotonic sequence bumped on every [`KeyFocus::activated`] notice.
    activation_seq: u64,
    /// Bounded ring of recent `(activation_seq, pid)` notices (newest last).
    recent_activations: VecDeque<(u64, i32)>,
}

/// Release the newest live theft older than `own`, trying [`ID_SLACK`] older
/// ids too in case another app stole in between. `release` says whether the
/// id was live.
fn release_newest_below(own: i32, mut release: impl FnMut(i32) -> bool) -> Option<i32> {
    (1..=ID_SLACK + 1)
        .map(|back| own.wrapping_sub(back))
        .find(|&id| id != 0 && release(id))
}

/// The guard over one window server.
#[derive(Clone, Copy)]
pub struct KeyFocus {
    native: &'static dyn KeyFocusNative,
    /// A desktop and a focus state other than the process-wide ones, for tests.
    own: Option<(&'static DesktopState, &'static FocusState)>,
}

impl KeyFocus {
    pub const fn new(native: &'static dyn KeyFocusNative) -> Self {
        Self { native, own: None }
    }

    pub(super) fn desktop(self) -> &'static DesktopState {
        self.own.map_or_else(desktop, |own| own.0)
    }

    pub(super) fn state(self) -> &'static FocusState {
        self.own.map_or_else(focus_state, |own| own.1)
    }

    fn with_keys<T>(self, f: impl FnOnce(&mut Keys) -> T) -> T {
        f(&mut self.state().lock().keys)
    }

    /// The app to give the front back to, unless the host leaves focus alone.
    pub fn prior(self) -> Option<i32> {
        DesktopMode::prior(|| self.native.frontmost())
    }

    pub fn undone(self) -> Undone {
        self.with_keys(|keys| keys.undone)
    }

    /// Ensure the native activation observer is installed and return the
    /// current activation-notice cursor for [`Self::saw_activation_since`].
    pub fn activation_cursor(self) -> u64 {
        self.native.observe();
        self.with_keys(|keys| keys.activation_seq)
    }

    /// Whether `pid` was observed activating strictly after `since_cursor`.
    /// Returns `true` conservatively if more than [`RECENT_ACTIVATIONS_CAP`]
    /// activation notices arrived since `since_cursor`.
    pub fn saw_activation_since(self, pid: i32, since_cursor: u64) -> bool {
        self.with_keys(|keys| {
            if keys.activation_seq.wrapping_sub(since_cursor) > keys.recent_activations.len() as u64
            {
                return true;
            }
            keys.recent_activations
                .iter()
                .rev()
                .take_while(|&&(seq, _)| seq != since_cursor)
                .any(|&(_, activated_pid)| activated_pid == pid)
        })
    }

    /// Whether an ordinary window of `target` sits above the topmost one of
    /// `front`.
    #[cfg(test)]
    pub(super) fn raised(self, target: i32, front: i32) -> bool {
        self.current_stack().raised(target, front)
    }

    #[cfg(test)]
    pub(super) fn current_stack(self) -> WindowStack {
        self.native.stack()
    }

    /// Whether opening a menu in `window` of the background app `pid` would
    /// raise that window over another app's window.
    ///
    /// The window server orders a menu's window group to the front, and that
    /// group includes the window the menu belongs to. The guard puts the
    /// user's window back about 20 ms later, but the raise is on screen for a
    /// frame or two first, so a background action must not open such a menu.
    /// Nothing is raised when the app is frontmost or when no other app's
    /// window sits above `window`. `stack` is asked only when that is open.
    pub fn menu_would_raise(
        self,
        pid: i32,
        window: u32,
        stack: impl FnOnce() -> WindowStack,
    ) -> bool {
        self.native.frontmost() != Some(pid) && stack().covered(pid, window)
    }

    /// Guard the user's key focus while the driver acts on `target` in the
    /// background, and for a short tail after the returned watch is dropped.
    /// `None` when the target is the app in front, when there is no other app
    /// in front, or when the native guard is unavailable; the action then runs
    /// exactly as it would without one. `stack` is the window order the caller
    /// has just read, if it has.
    pub fn protect(self, target: i32, stack: Option<&WindowStack>) -> Option<OrderWatch> {
        self.protect_with_front(target, None, stack)
    }

    /// Like [`Self::protect`], reusing `known_front` when the caller already
    /// read the frontmost process during the same action (`Some(front)`), and
    /// skipping the key-holder query when `target` is already frontmost.
    pub fn protect_with_front(
        self,
        target: i32,
        known_front: Option<Option<i32>>,
        stack: Option<&WindowStack>,
    ) -> Option<OrderWatch> {
        self.protect_with_front_inner(target, known_front, |_| match stack {
            Some(stack) => stack.clone(),
            None => self.native.stack(),
        })
    }

    /// Like [`Self::protect_with_front`], obtaining the current window stack
    /// lazily via `stack` only when `target` is behind a different frontmost
    /// app and no active watch already restores `(target, front)`.
    pub fn protect_with_front_lazy(
        self,
        target: i32,
        known_front: Option<Option<i32>>,
        stack: impl FnOnce() -> WindowStack,
    ) -> Option<OrderWatch> {
        self.protect_with_front_inner(target, known_front, |_| stack())
    }

    fn protect_with_front_inner(
        self,
        target: i32,
        known_front: Option<Option<i32>>,
        stack: impl FnOnce(i32) -> WindowStack,
    ) -> Option<OrderWatch> {
        if DesktopMode::foreground() || !self.native.available() {
            return None;
        }
        let front = match known_front {
            Some(known) => known?,
            None => self.native.frontmost()?,
        };
        if front == target || front == std::process::id() as i32 {
            return None;
        }
        // Listen to the process that holds key focus now. That is the one the
        // window server tells when a menu steals it, and it may be a panel of
        // another app than the one in front. Guard only when it is the app in
        // front: a launcher-style panel would otherwise see the id lookup.
        let holder = self.native.key_holder().unwrap_or(front);
        if holder != front {
            return None;
        }
        self.with_keys(|keys| keys.front = Some(front));
        // Watch first, so an idle listener cannot stop right after it was
        // found. If an active watch already restores `(target, front)` in this
        // epoch, its ordering is preserved, so a transient raise from an
        // earlier step is not mistaken for the user's resting window order.
        let undo = UndoWatch::arm_on(|| self.desktop());
        let watch = self.guard_order_with_stack(target, front, undo, || stack(front));
        if !self.listen(front) {
            return None;
        }
        // Without this one, the driver's id lookup would close the target's
        // menu.
        self.listen(target);
        Some(watch)
    }

    fn listen(self, pid: i32) -> bool {
        self.listener(pid).is_some() || self.native.listen(pid)
    }

    /// The live listener on `pid`.
    pub fn listener(self, pid: i32) -> Option<usize> {
        self.with_keys(|keys| {
            let of = keys.listeners.iter().find(|live| live.0 == pid);
            of.map(|&(_, listener)| listener)
        })
    }

    /// `listener` receives the notices of `pid` from now on.
    pub fn add_listener(self, pid: i32, listener: usize) {
        self.with_keys(|keys| {
            keys.listeners.retain(|live| live.0 != pid);
            keys.listeners.push((pid, listener));
        });
    }

    pub fn remove_listener(self, listener: usize) {
        self.with_keys(|keys| keys.listeners.retain(|live| live.1 != listener));
    }

    /// Whether `listener` on `pid` is still wanted, so the driver keeps none
    /// on the user's app between tasks. Forgets it when it is not.
    pub fn keep_listener(self, pid: i32, listener: usize) -> bool {
        let state = &mut *self.state().lock();
        let (rights, keys) = (&state.rights, &mut state.keys);
        let wanted = rights.guards(Some(pid)) || (keys.front == Some(pid) && rights.guards(None));
        let live = keys.listeners.contains(&(pid, listener));
        if !wanted {
            keys.listeners.retain(|live| *live != (pid, listener));
        }
        live && wanted
    }

    /// The app `listening`, the user's or a guarded target, was told that
    /// `thief` took key focus from it. Whether to swallow that notice.
    ///
    /// A theft by a target is only one to release while the driver acts on
    /// that target in the background. Once the driver has itself activated an
    /// app since, the theft is that activation, and releasing it would leave
    /// the target active without a key window.
    pub fn lost(self, listening: i32, thief: i64) -> bool {
        // A malformed pid is nobody's.
        let Ok(thief) = i32::try_from(thief) else {
            return false;
        };
        let state = self.state().lock();
        if thief == std::process::id() as i32 {
            let lookup = state.keys.lookup_until;
            return lookup.is_some_and(|until| Instant::now() < until);
        }
        let taken = state.keys.front == Some(listening) && state.rights.guards(Some(thief));
        drop(state);
        let release = std::thread::Builder::new().name("cua-key-focus-release".into());
        taken
            && release
                .spawn(move || self.take_back(thief, listening))
                .is_ok()
    }

    /// Give key focus back to `front` once the thief's menu is on screen.
    fn take_back(self, thief: i32, front: i32) {
        self.wait_for_menu(thief);
        self.restore_raise(thief, front, None);
        let released = self.release_theft();
        tracing::debug!(thief, released, "background key-focus theft");
    }

    fn wait_for_menu(self, pid: i32) {
        self.desktop()
            .poll(Instant::now() + MENU_WAIT, MENU_POLL, || {
                self.native.menu_shown(pid).then_some(())
            });
    }

    /// Release the theft a guarded target just made. Only once a listener
    /// reported it, so the target's menu holds the keyboard already: the
    /// target's theft is the newest live one below the driver's next id.
    fn release_theft(self) -> bool {
        self.with_keys(|keys| keys.lookup_until = Some(Instant::now() + LOOKUP_WINDOW));
        let Some(own) = self.native.steal() else {
            return false;
        };
        self.native.release(own);
        release_newest_below(own, |id| self.native.release(id)).is_some()
    }

    /// Put the user's window back above a target that raised its own while
    /// the user's app stayed in front. Reuses `known_front` when the caller
    /// just observed WindowServer's frontmost process with no intervening
    /// focus mutation.
    pub(super) fn restore_raise(self, target: i32, front: i32, known_front: Option<i32>) -> bool {
        let current = known_front.or_else(|| self.native.frontmost());
        current == Some(front) && self.restore_front(target, front, &self.native.stack())
    }

    fn restore_front(self, target: i32, front: i32, stack: &WindowStack) -> bool {
        if !stack.raised(target, front) {
            return false;
        }
        let restored = self.native.raise(front) || self.native.activate(front, true);
        if restored {
            self.native.reordered();
        }
        self.with_keys(|keys| keys.undone.raises += 1);
        tracing::debug!(
            target,
            front,
            restored,
            "restored the user's window above a background target"
        );
        true
    }

    /// Like [`Self::restore_raise`], and then put every other window that
    /// covered `target` back too. That takes one request per window, so only
    /// the order's own thread does it, and no action waits for it.
    pub(super) fn restore_order(self, target: i32, front: i32, known_front: Option<i32>) -> bool {
        let current = known_front.or_else(|| self.native.frontmost());
        if current != Some(front) {
            return false;
        }
        let mut stack = self.native.stack();
        let fronted = self.restore_front(target, front, &stack);
        // Another target's order is being restored. The next check comes soon.
        let Some(_restoring) = self.state().try_restore() else {
            return fronted;
        };
        if fronted {
            stack = self.native.stack();
        }
        let Some((covering, undo)) = self.state().lock().rights.displaced(target, front, &stack)
        else {
            return fronted;
        };
        // Once begun, finish also after the tail: halfway through, another
        // window can be above the user's.
        let owned = || undo.is_armed() && self.native.frontmost() == Some(front);
        // Each raise puts one window at the front, so go back to front.
        let mut restored = true;
        for window in covering.iter().rev().filter(|w| stack.0.contains(w)) {
            if !owned() {
                break;
            }
            restored &= self.native.raise_window(window.pid, window.id);
        }
        // The user's own window may not have risen, or they may have changed
        // to another one since `covering` was read.
        let top = |windows: &[StackedWindow]| {
            let mut ordinary = windows.iter().filter(|w| w.ordinary);
            ordinary.find(|w| w.pid == front).copied()
        };
        if (!restored || top(&stack.0) != top(&covering)) && owned() {
            self.native.raise(front);
        }
        self.state()
            .lock()
            .rights
            .restored(target, restored, Instant::now());
        self.native.reordered();
        if !fronted {
            self.with_keys(|keys| keys.undone.raises += 1);
        }
        tracing::debug!(
            target,
            front,
            restored,
            "restored the windows above a background target"
        );
        true
    }

    /// Undo a background target's self-activation: make the user's window
    /// frontmost and key again. `undo` says whether the activation is the
    /// target's own.
    #[cfg(test)]
    pub(super) fn revert(self, target: i32, front: i32, undo: &UndoWatch) -> bool {
        self.revert_observing_front(target, front, undo, None).0
    }

    /// Like [`Self::revert`], returning `(reverted, observed_front)`.
    /// `observed_front` is `Some(pid)` only when `revert` performed no focus
    /// mutation and freshly observed `pid` (so a following raise check can skip
    /// repeating the frontmost-process query).
    pub(super) fn revert_observing_front(
        self,
        target: i32,
        front: i32,
        undo: &UndoWatch,
        known_front: Option<i32>,
    ) -> (bool, Option<i32>) {
        if target == front {
            return (false, known_front);
        }
        let current = known_front.or_else(|| self.native.front_process());
        if current != Some(target) {
            return (false, current);
        }
        // The driver activated an app since `undo` was armed, or the user may
        // have switched to the target themselves.
        if !undo.may_undo(|| self.native.user_switched()) {
            return (false, current);
        }
        let started = Instant::now();
        // Front the exact window first: activating the app is only a request.
        let window = self.native.key_window(front);
        let restored = window.is_some_and(|window| self.native.return_key(front, window))
            && self.native.front_process() == Some(front);
        if !restored {
            self.native.activate(front, false);
        }
        self.with_keys(|keys| keys.undone.activations += 1);
        tracing::debug!(
            target,
            front,
            restored,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "reverted a background target's self-activation"
        );
        (true, None)
    }

    /// The shell reported that `pid` was activated. Returns the undo to run,
    /// if a lease asks for one.
    pub fn activated(self, pid: i32) -> Option<impl Fn() + Send + Sync + 'static> {
        self.with_keys(|keys| {
            keys.activation_seq = keys.activation_seq.wrapping_add(1);
            if keys.recent_activations.len() >= RECENT_ACTIVATIONS_CAP {
                keys.recent_activations.pop_front();
            }
            keys.recent_activations
                .push_back((keys.activation_seq, pid));
        });
        self.desktop().publish(Event::Focus(Window {
            pid: pid as u32,
            id: 0,
        }));
        self.state().activation_changed(
            pid,
            move || self.native.user_switched(),
            move || self.native.frontmost(),
            move |prior| {
                self.with_keys(|keys| keys.undone.activations += 1);
                self.native.activate(prior, false);
            },
        )
    }

    /// Undo activations by `target`, or by any app but `prior` and `allowed`,
    /// until the lease ends.
    pub fn suppress(
        self,
        target: Option<i32>,
        allowed: Option<i32>,
        prior: i32,
        origin: &'static str,
        undo: UndoWatch,
    ) -> Option<SuppressionLease> {
        if !undo.is_armed() {
            return None;
        }
        self.native.observe();
        tracing::trace!(target, allowed, prior, origin, "watching activations");
        Some(self.state().suppress(target, allowed, prior, undo))
    }

    /// Both protections for an action that runs on this blocking worker, unless
    /// `target` already is the user's app. For `stack` see [`Self::protect`].
    pub fn guard(
        self,
        target: i32,
        prior: Option<i32>,
        origin: &'static str,
        stack: Option<&WindowStack>,
    ) -> FocusGuard {
        self.guard_with_front(target, prior, prior.map(Some), origin, stack)
    }

    /// Like [`Self::guard`], evaluating `stack` lazily only when `target` is
    /// behind a different frontmost app and no active watch already covers it.
    pub fn guard_lazy(
        self,
        target: i32,
        prior: Option<i32>,
        origin: &'static str,
        stack: impl FnOnce() -> WindowStack,
    ) -> FocusGuard {
        self.guard_with_front_lazy(target, prior, prior.map(Some), origin, stack)
    }

    /// Like [`Self::guard_with_front`], obtaining the window stack lazily via
    /// `stack` only when needed.
    pub fn guard_with_front_lazy(
        self,
        target: i32,
        restore_to: Option<i32>,
        known_front: Option<Option<i32>>,
        origin: &'static str,
        stack: impl FnOnce() -> WindowStack,
    ) -> FocusGuard {
        if DesktopMode::foreground() || restore_to == Some(target) {
            return FocusGuard::default();
        }
        let undo = UndoWatch::arm_on(|| self.desktop());
        FocusGuard {
            lease: restore_to
                .and_then(|prior| self.suppress(Some(target), None, prior, origin, undo)),
            _key_focus: self.protect_with_front_lazy(target, known_front, stack),
        }
    }

    /// Like [`Self::guard`], distinguishing the `restore_to` pid passed to
    /// activation suppression from the caller's live `known_front` observation
    /// passed to [`Self::protect_with_front`] (`None` reads live frontmost).
    pub fn guard_with_front(
        self,
        target: i32,
        restore_to: Option<i32>,
        known_front: Option<Option<i32>>,
        origin: &'static str,
        stack: Option<&WindowStack>,
    ) -> FocusGuard {
        if DesktopMode::foreground() || restore_to == Some(target) {
            return FocusGuard::default();
        }
        let undo = UndoWatch::arm_on(|| self.desktop());
        FocusGuard {
            lease: restore_to
                .and_then(|prior| self.suppress(Some(target), None, prior, origin, undo)),
            _key_focus: self.protect_with_front(target, known_front, stack),
        }
    }

    /// [`Self::guard`] taken off the async runtime. Without a `target` it
    /// protects nothing.
    pub async fn hold(
        self,
        target: Option<i32>,
        prior: Option<i32>,
        origin: &'static str,
        stack: Option<WindowStack>,
    ) -> FocusGuard {
        match target.filter(|_| !DesktopMode::foreground() && prior != target) {
            Some(target) => {
                spawn_blocking(move || self.guard(target, prior, origin, stack.as_ref()))
                    .await
                    .unwrap_or_default()
            }
            None => FocusGuard::default(),
        }
    }

    /// [`Self::hold`] for as long as the asynchronous `action` runs, for a
    /// client outside this crate.
    pub async fn suppressed<F, Fut, R>(
        self,
        target: Option<i32>,
        prior: Option<i32>,
        origin: &'static str,
        stack: Option<WindowStack>,
        action: F,
    ) -> R
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = R>,
    {
        let held = self.hold(target, prior, origin, stack).await;
        let result = action().await;
        held.finish_async().await;
        result
    }
}

/// Suppression and key-focus protection of one action. Dropping an unfinished
/// guard releases both at once.
#[derive(Default)]
pub struct FocusGuard {
    lease: Option<SuppressionLease>,
    _key_focus: Option<OrderWatch>,
}

impl FocusGuard {
    /// The action is over; a late activation in answer to it is still undone.
    pub fn finish(self) {
        if let Some(lease) = self.lease {
            lease.expire_after(ACTIVATION_TAIL);
        }
    }

    /// Like [`Self::finish`], offloading `OrderWatch` cleanup to a blocking
    /// worker so its WindowServer checks never stall an async executor thread.
    pub async fn finish_async(mut self) {
        if let Some(lease) = self.lease.take() {
            lease.expire_after(ACTIVATION_TAIL);
        }
        if let Some(watch) = self._key_focus.take() {
            let _ = spawn_blocking(move || drop(watch)).await;
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard, PoisonError};

    pub(in crate::focus) const USER: i32 = -71;
    pub(in crate::focus) const TARGET: i32 = -72;
    const OTHER: i32 = -73;

    /// A window server that moves only when a test or the guard moves it.
    pub(in crate::focus) struct Desk {
        pub(in crate::focus) front: Option<i32>,
        pub(in crate::focus) key: Option<i32>,
        pub(in crate::focus) stack: WindowStack,
        pub(in crate::focus) user_switched: bool,
        /// Whether fronting an exact window works.
        pub(in crate::focus) obeys: bool,
        /// The window that `raise` puts in front, else the app's topmost.
        pub(in crate::focus) focused: Option<u32>,
        /// How long an app takes to raise one window.
        pub(in crate::focus) raise_delay: Duration,
        /// One window whose AXRaise fails, if any.
        pub(in crate::focus) deny_window: Option<(i32, u32)>,
        menu: bool,
        thefts: Vec<i32>,
        next_theft: i32,
        pub(in crate::focus) calls: Vec<String>,
        pub(in crate::focus) frontmost_calls: usize,
        pub(in crate::focus) front_process_calls: usize,
        key_holder_calls: usize,
    }

    impl Desk {
        /// Put the windows of `pid` in front of all others.
        pub(in crate::focus) fn lift(&mut self, pid: i32) {
            self.stack.0.sort_by_key(|w| w.pid != pid);
        }

        /// Put one window in front, leaving the others in their order.
        pub(in crate::focus) fn lift_window(&mut self, pid: i32, id: u32) {
            let Some(index) = self.stack.0.iter().position(|w| w.pid == pid && w.id == id) else {
                return;
            };
            let window = self.stack.0.remove(index);
            self.stack.0.insert(0, window);
        }
    }

    pub(in crate::focus) struct Fake {
        desk: Mutex<Desk>,
        focus: &'static FocusState,
    }

    impl Fake {
        fn activate_app(&self, guard: KeyFocus, pid: i32) {
            self.desk().front = Some(pid);
            if let Some(restore) = guard.activated(pid) {
                restore();
            }
        }

        pub(in crate::focus) fn desk(&self) -> MutexGuard<'_, Desk> {
            self.desk.lock().unwrap_or_else(PoisonError::into_inner)
        }

        pub(in crate::focus) fn called(&self, call: &str) -> usize {
            self.desk().calls.iter().filter(|c| *c == call).count()
        }

        fn call(&self, call: String) {
            self.desk().calls.push(call);
        }
    }

    pub(in crate::focus) fn win(pid: i32, ordinary: bool, id: u32) -> StackedWindow {
        StackedWindow { pid, id, ordinary }
    }

    /// Front to back.
    pub(in crate::focus) fn stack(windows: &[StackedWindow]) -> WindowStack {
        WindowStack(windows.to_vec())
    }

    /// The user's window over the target's, on a desktop of its own.
    pub(in crate::focus) fn desk() -> (&'static Fake, KeyFocus) {
        let fake: &'static Fake = Box::leak(Box::new(Fake {
            focus: Box::leak(Box::default()),
            desk: Mutex::new(Desk {
                front: Some(USER),
                key: Some(USER),
                stack: stack(&[win(USER, true, 5), win(TARGET, true, 3)]),
                user_switched: false,
                obeys: true,
                focused: None,
                raise_delay: Duration::ZERO,
                deny_window: None,
                menu: false,
                thefts: Vec::new(),
                next_theft: 40,
                calls: Vec::new(),
                frontmost_calls: 0,
                front_process_calls: 0,
                key_holder_calls: 0,
            }),
        }));
        let guard = KeyFocus {
            native: fake,
            own: Some((Box::leak(Box::default()), fake.focus)),
        };
        (fake, guard)
    }

    // A panel holds key focus, so the action suppresses activations without
    // also starting the order watcher that can independently return the key.
    fn activation_desk() -> (&'static Fake, KeyFocus) {
        let (fake, guard) = desk();
        fake.desk().key = Some(OTHER);
        (fake, guard)
    }

    impl KeyFocusNative for Fake {
        fn available(&self) -> bool {
            true
        }
        fn observe(&self) {}
        fn listen(&self, pid: i32) -> bool {
            self.call(format!("listen {pid}"));
            let keys = &mut self.focus.lock().keys;
            keys.listeners.push((pid, pid.unsigned_abs() as usize));
            true
        }
        fn frontmost(&self) -> Option<i32> {
            let mut desk = self.desk();
            desk.frontmost_calls += 1;
            desk.front
        }
        fn front_process(&self) -> Option<i32> {
            let mut desk = self.desk();
            desk.front_process_calls += 1;
            desk.front
        }
        fn key_holder(&self) -> Option<i32> {
            let mut desk = self.desk();
            desk.key_holder_calls += 1;
            desk.key
        }
        fn key_window(&self, pid: i32) -> Option<u32> {
            let desk = self.desk();
            desk.stack.0.iter().find(|w| w.pid == pid).map(|w| w.id)
        }
        fn stack(&self) -> WindowStack {
            self.desk().stack.clone()
        }
        fn menu_shown(&self, _: i32) -> bool {
            self.desk().menu
        }
        fn user_switched(&self) -> bool {
            self.desk().user_switched
        }
        fn return_key(&self, pid: i32, _: u32) -> bool {
            self.call(format!("return_key {pid}"));
            let mut desk = self.desk();
            if desk.obeys {
                (desk.front, desk.key) = (Some(pid), Some(pid));
            }
            desk.obeys
        }
        fn activate(&self, pid: i32, all_windows: bool) -> bool {
            self.call(format!("activate {pid} {all_windows}"));
            true
        }
        fn raise(&self, pid: i32) -> bool {
            self.call(format!("raise {pid}"));
            let mut desk = self.desk();
            if !desk.obeys {
                return false;
            }
            // Only the focused window rises, as with the native request.
            let top = desk.stack.0.iter().find(|w| w.pid == pid).map(|w| w.id);
            let window = desk.focused.or(top);
            if let Some(window) = window {
                desk.lift_window(pid, window);
            }
            true
        }
        fn raise_window(&self, pid: i32, window: u32) -> bool {
            self.call(format!("raise_window {pid} {window}"));
            let delay = self.desk().raise_delay;
            std::thread::sleep(delay);
            let mut desk = self.desk();
            if !desk.obeys || desk.deny_window == Some((pid, window)) {
                return false;
            }
            desk.lift_window(pid, window);
            true
        }
        fn steal(&self) -> Option<i32> {
            self.call("steal".into());
            let mut desk = self.desk();
            desk.next_theft += 1;
            let id = desk.next_theft;
            desk.thefts.push(id);
            Some(id)
        }
        fn release(&self, theft: i32) -> bool {
            let mut desk = self.desk();
            desk.calls.push(format!("release {theft}"));
            let live = desk.thefts.contains(&theft);
            desk.thefts.retain(|id| *id != theft);
            live
        }
    }

    pub(in crate::focus) fn eventually(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn the_targets_theft_is_the_newest_live_one_below_the_drivers() {
        // The target stole id 41 and the driver's lookup took 42.
        let mut tried = Vec::new();
        let released = release_newest_below(42, |id| {
            tried.push(id);
            id == 41
        });
        assert_eq!(released, Some(41));
        assert_eq!(tried, vec![41]);

        // Another app stole in between and already let go: skip its id.
        assert_eq!(release_newest_below(42, |id| id == 40), Some(40));

        // Nothing live within reach: nothing is released, and the search never
        // goes further back than the slack allows.
        let mut tried = Vec::new();
        let released = release_newest_below(42, |id| {
            tried.push(id);
            false
        });
        assert_eq!(released, None);
        assert_eq!(tried, vec![41, 40, 39, 38]);

        // Id 0 means "no theft" and is never released.
        let mut tried = Vec::new();
        release_newest_below(2, |id| {
            tried.push(id);
            false
        });
        assert!(!tried.contains(&0));
    }

    #[test]
    fn a_target_window_above_the_users_window_is_detected() {
        let raised = stack(&[win(42, true, 5), win(7, true, 4), win(7, true, 3)]);
        assert!(raised.raised(42, 7));
        let below = stack(&[win(7, true, 5), win(42, true, 3)]);
        assert!(!below.raised(42, 7));
        // A menu-level window does not count; only ordinary windows are raised.
        let menu_only = stack(&[win(42, false, 9), win(7, true, 4), win(42, true, 2)]);
        assert!(!menu_only.raised(42, 7));
        // Without a window of either app there is nothing to restore.
        assert!(!stack(&[win(42, true, 9)]).raised(42, 7));
    }

    #[test]
    fn windows_above_the_target_are_taken_in_order() {
        let ordered = stack(&[
            win(USER, true, 5),
            win(OTHER, false, 8),
            win(USER, true, 6),
            win(OTHER, true, 4),
            win(TARGET, true, 7),
            win(TARGET, true, 3),
            win(OTHER, true, 2),
        ]);
        let covering = ordered.covering(TARGET);
        assert_eq!(
            covering,
            vec![
                win(USER, true, 5),
                win(USER, true, 6),
                win(OTHER, true, 4),
                win(TARGET, true, 7)
            ]
        );
        assert!(stack(&[win(OTHER, true, 2)]).covering(TARGET).is_empty());
        assert!(!ordered.displaced(TARGET, &covering));

        let raised = stack(&[
            win(TARGET, true, 3),
            win(USER, true, 5),
            win(USER, true, 6),
            win(OTHER, true, 4),
            win(TARGET, true, 7),
        ]);
        assert!(raised.displaced(TARGET, &covering));
    }

    #[test]
    fn a_menu_would_raise_a_window_that_another_app_covers() {
        // The target's window 3 sits under the user's window 5.
        let under = stack(&[win(7, true, 5), win(42, true, 3)]);
        assert!(under.covered(42, 3));
        // Already in front of every other app's window: nothing moves.
        let on_top = stack(&[win(42, true, 5), win(7, true, 3)]);
        assert!(!on_top.covered(42, 5));
        // The target's own windows, menus and the menu bar do not count.
        let own_and_menus = stack(&[
            win(7, false, 7),
            win(7, false, 6),
            win(42, true, 4),
            win(42, true, 3),
        ]);
        assert!(!own_and_menus.covered(42, 3));
        // A window that is not on screen is not judged here.
        assert!(!under.covered(42, 99));

        let (fake, guard) = desk();
        assert!(guard.menu_would_raise(TARGET, 3, || fake.stack()));
        fake.desk().front = Some(TARGET);
        let unread = || panic!("the app in front needs no window order");
        assert!(!guard.menu_would_raise(TARGET, 3, unread));
    }

    #[test]
    fn only_the_targets_own_activation_is_reverted() {
        let (fake, guard) = desk();
        let undo = || UndoWatch::arm_on(|| guard.desktop());
        let revert = |target, front| guard.revert(target, front, &undo());
        // The user's app is still in front, or a third app took it (not ours to
        // undo), or nothing is known.
        for front in [Some(USER), Some(OTHER), None] {
            fake.desk().front = front;
            assert!(!revert(TARGET, USER));
        }
        fake.desk().front = Some(TARGET);
        // A target that is the user's app is never reverted.
        assert!(!revert(TARGET, TARGET));
        fake.desk().user_switched = true;
        assert!(!revert(TARGET, USER), "the user's own switch");
        fake.desk().user_switched = false;
        assert!(fake.desk().calls.is_empty());

        let before = guard.undone();
        assert!(revert(TARGET, USER));
        assert_eq!(fake.desk().front, Some(USER));
        assert_eq!(fake.desk().calls, [format!("return_key {USER}")]);
        assert_eq!(guard.undone().activations, before.activations + 1);

        // Fronting the exact window failed: ask for the app.
        (fake.desk().front, fake.desk().obeys) = (Some(TARGET), false);
        assert!(revert(TARGET, USER));
        assert_eq!(fake.called(&format!("activate {USER} false")), 1);
    }

    #[test]
    fn a_raise_is_put_back_only_while_the_users_app_is_in_front() {
        let (fake, guard) = desk();
        assert!(
            !guard.restore_raise(TARGET, USER, None),
            "nothing was raised"
        );
        fake.desk().lift(TARGET);
        fake.desk().front = Some(OTHER);
        assert!(
            !guard.restore_raise(TARGET, USER, None),
            "a third app is in front"
        );
        assert!(fake.desk().calls.is_empty());

        fake.desk().front = Some(USER);
        let before = guard.undone();
        assert!(guard.restore_raise(TARGET, USER, None));
        assert!(!guard.raised(TARGET, USER));
        assert_eq!(guard.undone().raises, before.raises + 1);

        // The app cannot raise its own window: activate it with all of them.
        fake.desk().lift(TARGET);
        fake.desk().obeys = false;
        assert!(guard.restore_raise(TARGET, USER, None));
        assert_eq!(fake.called(&format!("activate {USER} true")), 1);
    }

    #[test]
    fn a_guarded_action_restores_every_window_above_its_target() {
        let (fake, guard) = desk();
        let original = stack(&[
            win(USER, true, 5),
            win(USER, true, 6),
            win(OTHER, true, 4),
            win(TARGET, true, 3),
        ]);
        fake.desk().stack = original.clone();
        let watch = guard.protect(TARGET, None).expect("guarded");
        fake.desk().stack = stack(&[
            win(TARGET, true, 3),
            win(USER, true, 5),
            win(USER, true, 6),
            win(OTHER, true, 4),
        ]);
        eventually("every covering window is restored above the target", || {
            fake.desk().stack == original
        });
        drop(watch);
    }

    /// Arming the guard runs before every background action, while the user may
    /// be typing. It must not steal key focus: a key event that reached the
    /// window server in that instant would go to the driver and be lost.
    #[test]
    fn protect_with_front_lazy_skips_stack_when_target_frontmost_or_already_restoring() {
        let (_, guard) = desk();
        let mut stack_calls = 0usize;
        // Target already frontmost -> stack closure not called.
        assert!(guard
            .protect_with_front_lazy(TARGET, Some(Some(TARGET)), || {
                stack_calls += 1;
                WindowStack(Vec::new())
            })
            .is_none());
        assert_eq!(stack_calls, 0);

        // First call behind USER inspects stack once.
        let first = guard.protect_with_front_lazy(TARGET, Some(Some(USER)), || {
            stack_calls += 1;
            WindowStack(Vec::new())
        });
        assert!(first.is_some());
        assert_eq!(stack_calls, 1);

        // While an active watch already restores (TARGET, USER), stack is not queried again.
        let second = guard.protect_with_front_lazy(TARGET, Some(Some(USER)), || {
            stack_calls += 1;
            WindowStack(Vec::new())
        });
        assert!(second.is_some());
        assert_eq!(stack_calls, 1);
        drop(second);
        drop(first);
    }

    #[test]
    fn arming_the_guard_listens_but_never_moves_key_focus() {
        let (fake, guard) = desk();
        let watch = guard.protect(TARGET, None).expect("guarded");
        let listening = [format!("listen {USER}"), format!("listen {TARGET}")];
        assert_eq!(fake.desk().calls, listening);
        drop(guard.protect(TARGET, None).expect("again"));
        assert_eq!(fake.desk().calls, listening, "one listener per app");
        drop(watch);
        assert!(guard.protect(USER, None).is_none(), "the app in front");
        fake.desk().key = Some(OTHER);
        assert!(
            guard.protect(TARGET, None).is_none(),
            "a panel holds key focus"
        );
    }

    #[test]
    fn protect_with_front_reuses_known_front_and_skips_key_holder_when_target_frontmost() {
        let (fake, guard) = desk();
        // When target is already frontmost, neither frontmost() nor key_holder() runs.
        assert!(guard
            .protect_with_front(TARGET, Some(Some(TARGET)), None)
            .is_none());
        assert_eq!(fake.desk().frontmost_calls, 0);
        assert_eq!(fake.desk().key_holder_calls, 0);

        // When known_front is Some(None), frontmost() is not re-read.
        assert!(guard.protect_with_front(TARGET, Some(None), None).is_none());
        assert_eq!(fake.desk().frontmost_calls, 0);

        // When another app is known frontmost, frontmost() is skipped and key_holder() runs once.
        let watch = guard
            .protect_with_front(TARGET, Some(Some(USER)), None)
            .expect("guarded");
        assert_eq!(fake.desk().frontmost_calls, 0);
        assert_eq!(fake.desk().key_holder_calls, 1);
        drop(watch);
    }

    #[test]
    fn guard_with_front_separates_restore_to_from_live_frontmost() {
        let (fake, guard) = desk();
        // Simulate a failed AX hit-test where TARGET is now frontmost while the
        // suppression lease must still restore USER.
        {
            let mut d = fake.desk();
            d.front = Some(TARGET);
            d.key = Some(USER);
        }
        let lease = guard.guard_with_front(TARGET, Some(USER), None, "test.fallthrough", None);
        assert_eq!(fake.desk().frontmost_calls, 1);
        assert_eq!(
            fake.desk().key_holder_calls,
            0,
            "live frontmost is TARGET so key_holder must not be queried for stale USER"
        );
        assert!(lease._key_focus.is_none());
        // Suppression lease still restores USER when TARGET activates.
        fake.activate_app(guard, TARGET);
        assert_eq!(fake.called(&format!("activate {USER} false")), 1);
        drop(lease);
    }

    #[test]
    fn a_targets_theft_is_swallowed_and_released_once_its_menu_shows() {
        let (fake, guard) = desk();
        let own = i64::from(std::process::id() as i32);
        let watch = guard.protect(TARGET, None).expect("guarded");
        // The target opened a menu, which also lifted its window.
        let theft = fake.steal().expect("a theft");
        {
            let mut desk = fake.desk();
            desk.calls.clear();
            desk.lift(TARGET);
            desk.menu = true;
        }
        assert!(!guard.lost(USER, own), "no lookup is running");
        assert!(!guard.lost(USER, i64::from(OTHER)), "another app's theft");
        assert!(!guard.lost(USER, i64::MAX), "a malformed pid");
        assert!(!guard.lost(TARGET, i64::from(TARGET)), "not the user's app");
        assert!(guard.lost(USER, i64::from(TARGET)));
        eventually("the theft is released", || {
            fake.called(&format!("release {theft}")) == 1
        });
        assert!(fake.desk().thefts.is_empty());
        assert!(!guard.raised(TARGET, USER));
        // The driver's own lookup must not close the target's menu.
        assert!(guard.lost(TARGET, own));
        drop(watch);
    }

    /// A listener lives as long as a guarded target needs it, and a newer one on
    /// the same process retires the older one.
    #[test]
    fn a_listener_ends_with_the_last_guarded_target() {
        let (_, guard) = desk();
        let undo = UndoWatch::arm_on(|| guard.desktop());
        let watch = guard.guard_order(TARGET, USER, undo, None);
        guard.with_keys(|keys| keys.front = Some(USER));
        for (pid, listener) in [(USER, 1), (TARGET, 2), (OTHER, 3)] {
            guard.add_listener(pid, listener);
        }
        assert!(
            guard.keep_listener(USER, 1) && guard.keep_listener(TARGET, 2),
            "a live lease"
        );
        assert!(!guard.keep_listener(TARGET, 4), "not the registered one");
        drop(watch);
        assert!(guard.keep_listener(TARGET, 2), "the tail after the lease");
        assert!(!guard.keep_listener(OTHER, 3), "nothing acts on it");
        assert_eq!(guard.listener(OTHER), None);
        guard.remove_listener(2);
        assert_eq!(guard.listener(TARGET), None);
    }

    #[test]
    fn activation_restore_waits_for_dispatch_and_rechecks_ownership() {
        let (fake, guard) = desk();
        let suppress = || {
            guard.state().suppress(
                Some(TARGET),
                None,
                USER,
                UndoWatch::arm_on(|| guard.desktop()),
            )
        };
        let lease = suppress();
        fake.desk().front = Some(TARGET);
        let restore = guard.activated(TARGET).unwrap();
        assert_eq!(fake.desk().frontmost_calls, 0);
        assert_eq!(guard.undone().activations, 0);
        drop(lease);
        let _replacement = suppress();
        restore();
        let restore = guard.activated(TARGET).unwrap();
        fake.desk().front = Some(OTHER);
        restore();
        fake.desk().front = Some(TARGET);
        let restore = guard.activated(TARGET).unwrap();
        fake.desk().user_switched = true;
        restore();
        assert_eq!(fake.called(&format!("activate {USER} false")), 0);
        assert_eq!(guard.undone().activations, 0);
    }

    #[test]
    fn an_activation_is_undone_only_for_its_app() {
        let (fake, guard) = activation_desk();
        let lease = guard.guard(TARGET, Some(USER), "test.activated", None);
        let before = guard.undone();
        fake.activate_app(guard, TARGET);
        assert_eq!(fake.called(&format!("activate {USER} false")), 1);
        assert_eq!(guard.undone().activations, before.activations + 1);
        fake.activate_app(guard, OTHER);
        assert_eq!(fake.called(&format!("activate {USER} false")), 1);
        drop(lease);
        fake.activate_app(guard, TARGET);
        assert_eq!(fake.called(&format!("activate {USER} false")), 1, "over");
    }

    #[tokio::test]
    async fn an_action_is_protected_until_shortly_after_it_ends() {
        let (fake, guard) = activation_desk();
        let held = guard
            .hold(Some(TARGET), Some(USER), "test.held", None)
            .await;
        fake.activate_app(guard, TARGET);
        assert_eq!(fake.called(&format!("activate {USER} false")), 1);
        // Check the scheduled tail without racing its 50 ms expiry.
        let finishing = Instant::now();
        held.finish_async().await;
        let until = guard
            .state()
            .suppression_until(TARGET)
            .expect("late activation");
        assert!((finishing + ACTIVATION_TAIL..=Instant::now() + ACTIVATION_TAIL).contains(&until));

        // Neither the user's own app nor a foreground host is guarded.
        let (fake, guard) = desk();
        let own = guard.hold(Some(USER), Some(USER), "test.own", None).await;
        fake.activate_app(guard, USER);
        own.finish_async().await;
        DesktopMode::Foreground
            .scope(async {
                let direct = guard
                    .hold(Some(TARGET), Some(USER), "test.direct", None)
                    .await;
                fake.activate_app(guard, TARGET);
                direct.finish_async().await;
            })
            .await;
        assert_eq!(fake.called(&format!("activate {USER} false")), 0);
    }

    #[tokio::test]
    async fn focus_guard_finish_async_completes_order_watch_and_expires_lease() {
        let (fake, guard) = desk();
        fake.desk().front = Some(USER);
        fake.desk().stack = stack(&[win(TARGET, true, 3), win(USER, true, 5)]);
        let focus_guard = guard.guard_with_front(
            TARGET,
            Some(USER),
            Some(Some(USER)),
            "test.finish_async",
            Some(&stack(&[win(USER, true, 5), win(TARGET, true, 3)])),
        );
        focus_guard.finish_async().await;
        assert!(fake.called(&format!("raise {USER}")) >= 1);
    }

    #[test]
    fn activation_cursor_tracks_target_pid_and_fails_closed_on_overflow() {
        let (_fake, guard) = desk();
        let c0 = guard.activation_cursor();
        assert!(!guard.saw_activation_since(TARGET, c0));

        // Unrelated PID does not trigger target activation.
        guard.activated(USER);
        assert!(!guard.saw_activation_since(TARGET, c0));
        assert!(guard.saw_activation_since(USER, c0));

        // Target PID activation is visible against earlier cursors, not newer ones.
        guard.activated(TARGET);
        assert!(guard.saw_activation_since(TARGET, c0));
        let c1 = guard.activation_cursor();
        assert!(!guard.saw_activation_since(TARGET, c1));

        // Overflowing the bounded ring fails closed (`true`) for stale cursors.
        for _ in 0..=RECENT_ACTIVATIONS_CAP {
            guard.activated(USER);
        }
        assert!(guard.saw_activation_since(TARGET, c1));
    }
}

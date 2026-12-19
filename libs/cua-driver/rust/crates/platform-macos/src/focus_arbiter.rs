// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One rule for whether the driver may undo an app's activation.
//!
//! Several watchers put the user's app back in front: the activation
//! observer ([`crate::focus_steal`]), the key-focus guard's revert and order
//! watch ([`crate::key_focus_guard`]), launch_app's late-activation watchdog
//! and the browser attach watcher. Each action arms one [`UndoWatch`] and
//! asks [`UndoWatch::decide`] before it undoes anything. It must leave the change
//! alone when the driver itself has made an app frontmost since then
//! ([`note_intentional`]), or when the user pressed a mouse button or
//! a modifier key since the action was armed. An input generation retains
//! that evidence even when the first activation notice is delayed. A watch that left a
//! change alone stays that way, so a later check does not undo the user's
//! switch once the input is a second old.
//!
//! The arbiter also holds the one lease an action leaves armed after its
//! result returns (the window-change detector's detached watch). A driver
//! activation ends it, and so does the next action ([`end_detached`]).
//!
//! Every driver activation (bring_to_front, launch_app, foreground delivery,
//! `apps::activate_pid`, `skylight::make_exact_window_key`) calls
//! [`note_intentional`]. Putting the user's app back (`apps::reactivate_app`,
//! `skylight::return_key_to`) does not, so an undo never cancels the watcher
//! that made it, or another watcher armed for the same action.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::focus_steal::SuppressionLease;

#[path = "focus_activity.rs"]
mod activity;

static EPOCH: AtomicU64 = AtomicU64::new(0);

/// The count of driver activations when a watcher was armed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Epoch(u64);

impl Epoch {
    pub fn now() -> Self {
        Self(EPOCH.load(Ordering::SeqCst))
    }

    /// No driver activation since this epoch was taken.
    pub fn is_current(self) -> bool {
        self == Self::now()
    }

    #[cfg(test)]
    pub(crate) fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

/// Record an activation the driver asked for. Watchers armed before it no
/// longer undo anything, and the detached lease is released.
pub fn note_intentional() {
    EPOCH.fetch_add(1, Ordering::SeqCst);
    end_detached();
}

/// The lease an action keeps after its result returned, and its id.
static DETACHED: Mutex<Option<(u64, Option<SuppressionLease>)>> = Mutex::new(None);
static NEXT_DETACHED: AtomicU64 = AtomicU64::new(1);

fn detached() -> std::sync::MutexGuard<'static, Option<(u64, Option<SuppressionLease>)>> {
    DETACHED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Keep `lease` armed after its action returned, replacing any earlier one.
/// Returns the id [`holds_detached`] and [`release_detached`] take.
pub fn detach(lease: Option<SuppressionLease>) -> u64 {
    let id = NEXT_DETACHED.fetch_add(1, Ordering::Relaxed);
    let previous = detached().replace((id, lease));
    drop(previous);
    id
}

/// Whether the lease detached as `id` is still held.
pub fn holds_detached(id: u64) -> bool {
    detached().as_ref().is_some_and(|(held, _)| *held == id)
}

/// Release the lease detached as `id`, if it is still the one held.
pub fn release_detached(id: u64) {
    let mut slot = detached();
    let released = slot.take_if(|(held, _)| *held == id);
    drop(slot);
    drop(released);
}

/// Release the detached lease. The driver's next action supersedes the
/// previous one's watch.
pub fn end_detached() {
    let released = detached().take();
    drop(released);
}

#[cfg(test)]
pub(crate) fn has_detached() -> bool {
    detached().is_some()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Undo,
    Leave,
}

/// One action's right to undo activations, shared by all its leases and
/// loops.
#[derive(Clone, Debug)]
pub struct UndoWatch(Arc<WatchState>);

#[derive(Debug)]
struct WatchState {
    armed: Epoch,
    input: activity::Stamp,
    /// Set by the first Leave. A lock, so two watchers of one action that
    /// decide at once cannot see Undo after the other saw Leave.
    left: Mutex<bool>,
}

impl UndoWatch {
    pub fn arm() -> Self {
        activity::start();
        let watch = Self::armed_at(Epoch::now());
        // Preserve the conservative pre-action grace period. Later decisions
        // use the retained generation, not the age of the last event (#9192).
        if activity::recent() || user_switched_recently() {
            watch.leave();
        }
        watch
    }

    pub(crate) fn armed_at(armed: Epoch) -> Self {
        Self(Arc::new(WatchState {
            armed,
            input: activity::snapshot(),
            left: Mutex::new(false),
        }))
    }

    pub fn epoch(&self) -> Epoch {
        self.0.armed
    }

    /// Poll only in-memory state while waiting for the browser to activate.
    /// A restore still needs the native health checks in `decide`.
    pub(crate) fn needs_rearm(&self) -> bool {
        self.decide_with(Epoch::now, || {
            activity::observed().invalidates(self.0.input)
        }) == Decision::Leave
    }

    /// Recheck the same decision before every order/key-focus restoration.
    /// User activity and monitoring loss permanently disarm all action clones.
    pub fn is_armed(&self) -> bool {
        self.decide() == Decision::Undo
    }

    /// Leave every change alone from now on, as after a `Leave`.
    pub fn leave(&self) {
        *self.left() = true;
    }

    /// Whether this watch has left a change alone.
    pub fn has_left(&self) -> bool {
        *self.left()
    }

    fn left(&self) -> std::sync::MutexGuard<'_, bool> {
        self.0
            .left
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether the activation just observed may be undone. Call it only when
    /// there is one to undo: a `Leave` is final for this watch.
    pub fn decide(&self) -> Decision {
        self.decide_with(Epoch::now, || {
            activity::snapshot().invalidates(self.0.input)
        })
    }

    fn decide_with(
        &self,
        now: impl FnOnce() -> Epoch,
        user_switched: impl FnOnce() -> bool,
    ) -> Decision {
        let mut left = self.left();
        if !*left && self.0.armed == now() && !user_switched() {
            Decision::Undo
        } else {
            *left = true;
            Decision::Leave
        }
    }
}

/// A hardware mouse-down or modifier change within this long before an
/// activation means the user may have caused it.
const USER_SWITCH_WINDOW_S: f64 = 1.0;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
    fn CGEventSourceButtonState(state: i32, button: u32) -> bool;
}

/// The event types that mean the user is working the mouse or keyboard:
/// button down and up (left, right, other), drags, key down and up, modifier
/// changes and scrolling. Pointer motion is read separately, with a shorter
/// threshold: a hand that has just moved the pointer is about to click or type,
/// but a pointer at rest on a trackpad is not a gesture to wait out.
const USER_INPUT_EVENTS: [u32; 13] = [1, 2, 3, 4, 6, 7, 10, 11, 12, 22, 25, 26, 27];

/// What the user is doing with the real hardware right now, for
/// [`cua_driver_core::user_activity`]: whether a mouse button is down, and how
/// long ago the last button, key, modifier or scroll event was.
///
/// Both readings come from the HID system state, which counts only events
/// that entered through the HID layer (the hardware). Events the driver posts
/// straight to a process (`SLEventPostToPid`, the route of every background
/// action) never enter it, so they are not mistaken for the user. A driver
/// action that posts at the HID tap (foreground delivery, a desktop-scope
/// click) is visible here; that errs toward waiting, never toward flashing.
pub fn user_activity() -> cua_driver_core::user_activity::Activity {
    const HID_SYSTEM_STATE: i32 = 1;
    let button_held =
        (0..3).any(|button| unsafe { CGEventSourceButtonState(HID_SYSTEM_STATE, button) });
    let since_last_input = USER_INPUT_EVENTS
        .into_iter()
        .map(|kind| unsafe { CGEventSourceSecondsSinceLastEventType(HID_SYSTEM_STATE, kind) })
        .filter(|since| since.is_finite() && *since >= 0.0)
        .min_by(f64::total_cmp)
        .map(std::time::Duration::from_secs_f64);
    let since_pointer_motion = {
        const MOUSE_MOVED: u32 = 5;
        let since =
            unsafe { CGEventSourceSecondsSinceLastEventType(HID_SYSTEM_STATE, MOUSE_MOVED) };
        (since.is_finite() && since >= 0.0).then(|| std::time::Duration::from_secs_f64(since))
    };
    cua_driver_core::user_activity::Activity {
        button_held,
        since_last_input,
        since_pointer_motion,
    }
}

/// Whether the user pressed a mouse button or a modifier key on the real
/// hardware just now. Events the driver posts to a pid do not count.
fn user_switched_recently() -> bool {
    const HID_SYSTEM_STATE: i32 = 1;
    const LEFT_MOUSE_DOWN: u32 = 1;
    const RIGHT_MOUSE_DOWN: u32 = 3;
    const FLAGS_CHANGED: u32 = 12;
    [LEFT_MOUSE_DOWN, RIGHT_MOUSE_DOWN, FLAGS_CHANGED]
        .into_iter()
        .any(|kind| {
            let since = unsafe { CGEventSourceSecondsSinceLastEventType(HID_SYSTEM_STATE, kind) };
            since.is_finite() && since < USER_SWITCH_WINDOW_S
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_watch_is_disarmed_once_it_leaves_a_change() {
        let armed = Epoch::now();
        let watch = UndoWatch::armed_at(armed);
        assert_eq!(watch.decide_with(|| armed, || true), Decision::Leave);
        assert!(!watch.is_armed());
        let watch = UndoWatch::armed_at(armed);
        watch.leave();
        assert!(!watch.is_armed());
        assert_eq!(watch.decide_with(|| armed, || false), Decision::Leave);
    }

    #[test]
    fn an_undo_needs_its_own_epoch_and_no_user_input() {
        let armed = Epoch::now();
        let watch = UndoWatch::armed_at(armed);
        assert_eq!(watch.decide_with(|| armed, || false), Decision::Undo);
        assert_eq!(watch.decide_with(|| armed, || false), Decision::Undo);
        // The driver activated an app since the watcher was armed.
        let watch = UndoWatch::armed_at(armed);
        assert_eq!(
            watch.decide_with(|| armed.next(), || false),
            Decision::Leave
        );
        // The user clicked or held a modifier just now.
        let watch = UndoWatch::armed_at(armed);
        assert_eq!(watch.decide_with(|| armed, || true), Decision::Leave);
    }

    /// The user switched to the target while one lease watched; a later check
    /// by another lease or loop of the same action, after the input is old,
    /// must not undo that switch.
    #[test]
    fn a_left_change_stays_left_for_the_whole_action() {
        let armed = Epoch::now();
        let watch = UndoWatch::armed_at(armed);
        let loop_after = watch.clone();
        assert_eq!(watch.decide_with(|| armed, || true), Decision::Leave);
        assert_eq!(loop_after.decide_with(|| armed, || false), Decision::Leave);
    }
}

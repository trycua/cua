// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! An app that believes it is active while the user's app stays in front.

use super::{unpoisoned, FocusState, State};
use cua_driver_core::desktop_state::{check_abort, desktop, Dispatch};
use std::time::{Duration, Instant};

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
    /// The person stopped the agent first.
    Stopped,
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
    focus: &'static FocusState,
    native: &'static dyn AppActivation,
}

impl FocusState {
    /// Activate `pid` through `window_id`, or join its confirmed activation.
    pub fn hold_active(
        &'static self,
        native: &'static dyn AppActivation,
        pid: i32,
        window_id: u32,
    ) -> Result<ActivationLease, NotActivated> {
        let lease = || ActivationLease {
            focus: self,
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
        if check_abort().is_err() {
            return Err(NotActivated::Stopped);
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
        if !desktop().confirm(deadline, || native.confirmed(pid)) {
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
        let Self { focus, native } = *self;
        let mut state = focus.lock();
        let app = state.held_app.as_mut().expect("a held app stays active");
        app.holders -= 1;
        let idle = (app.holders == 0).then(Instant::now);
        app.idle = idle;
        drop(state);
        focus.changed.notify_all();
        if let Some(idle) = idle {
            std::thread::spawn(move || {
                std::thread::sleep(IDLE_DEACTIVATE);
                focus.expire_active(native, idle);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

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

    fn apps() -> (&'static Apps, &'static FocusState) {
        (Box::leak(Box::default()), Box::leak(Box::default()))
    }

    /// When the last holder let go.
    fn idle_since(focus: &FocusState) -> Instant {
        let held = focus.lock().held_app.expect("an app is held");
        held.idle.expect("nobody uses it")
    }

    /// Acquire on a thread of its own, and answer once that thread is done.
    fn acquiring(
        apps: &'static Apps,
        focus: &'static FocusState,
        pid: i32,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || drop(focus.hold_active(apps, pid, 2).unwrap()))
    }

    /// Long enough for a waiting thread to act wrongly.
    fn a_moment() {
        std::thread::sleep(Duration::from_millis(50));
    }

    #[test]
    fn nobody_acts_while_an_activation_or_a_deactivation_is_unsettled() {
        for pid in [APP, OTHER] {
            let (apps, focus) = apps();
            focus.lock().held_app = Some(HeldApp {
                pid: APP,
                window_id: 1,
                settled: false,
                holders: 1,
                idle: None,
            });
            let next = acquiring(apps, focus, pid);
            a_moment();
            assert!(!next.is_finished() && apps.posts().is_empty());
            // The deactivation went out: anybody may activate again.
            focus.lock().held_app = None;
            focus.changed.notify_all();
            next.join().unwrap();
            assert_eq!(apps.posts(), [(pid, 2, true)]);
        }
    }

    #[test]
    fn another_app_waits_while_actions_are_in_flight() {
        let (apps, focus) = apps();
        let action = focus.hold_active(apps, APP, 1).unwrap();
        let next = acquiring(apps, focus, OTHER);
        a_moment();
        assert!(!next.is_finished());
        assert_eq!(apps.posts(), [(APP, 1, true)]);
        drop(action);
        next.join().unwrap();
        assert_eq!(apps.posts()[1..], [(APP, 1, false), (OTHER, 2, true)]);
    }

    #[test]
    fn a_burst_shares_one_activation_until_it_goes_quiet() {
        let (apps, focus) = apps();
        let first = focus.hold_active(apps, APP, 1).unwrap();
        let second = focus.hold_active(apps, APP, 1).unwrap();
        drop(first);
        drop(second);
        let idle = idle_since(focus);
        // An action that joins before the timer fires keeps the app active.
        let third = focus.hold_active(apps, APP, 1).unwrap();
        focus.expire_active(apps, idle);
        assert_eq!(apps.posts(), [(APP, 1, true)]);
        drop(third);
        focus.expire_active(apps, idle);
        assert_eq!(apps.posts().len(), 1, "a later action used it");
        focus.expire_active(apps, idle_since(focus));
        assert_eq!(apps.posts(), [(APP, 1, true), (APP, 1, false)]);
        assert!(focus.lock().held_app.is_none());
    }

    #[test]
    fn the_next_app_takes_over_after_the_first_ones_deactivation() {
        let (apps, focus) = apps();
        drop(focus.hold_active(apps, APP, 1).unwrap());
        let _other = focus.hold_active(apps, OTHER, 2).unwrap();
        assert_eq!(
            apps.posts(),
            [(APP, 1, true), (APP, 1, false), (OTHER, 2, true)]
        );
    }

    #[test]
    fn an_app_that_never_reports_itself_active_is_deactivated_and_refused() {
        let (apps, focus) = apps();
        let refused = focus.hold_active(apps, DEAF, 3).err();
        assert_eq!(refused, Some(NotActivated::Unconfirmed));
        assert_eq!(apps.posts(), [(DEAF, 3, true), (DEAF, 3, false)]);
        assert!(focus.hold_active(apps, APP, 1).is_ok(), "free again");
    }
}

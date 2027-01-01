// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Who disabled a window, and who has to enable it again.
//!
//! The foreground-steal shield (`uia::fg_bypass`) disables a window that
//! belongs to someone else's app while a UI Automation call runs. Two things
//! can happen meanwhile, and neither may leave the app's window dead to the
//! user's input:
//!
//! - Another shield covers the same window. A pattern call whose handler opened
//!   a dialog outlives its own tool call and keeps its shield up, so the next
//!   call finds the window already disabled, by us.
//! - The app had disabled the window for its own modal dialog, and the shielded
//!   call closes that dialog, so the app enables the window again.
//!
//! Shields are therefore counted per window. The last one to go enables the
//! window if any of them disabled it. A window the app disabled is the app's to
//! enable, so a shield never disables a window on its way out.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

/// Enables or disables a window, and says whether it was enabled before.
pub(crate) type SetEnabled = fn(window: isize, enabled: bool) -> bool;

pub(crate) struct Shields {
    set_enabled: SetEnabled,
    windows: Mutex<Option<HashMap<isize, Weak<Mutex<Shielded>>>>>,
}

#[derive(Default)]
struct Shielded {
    holders: usize,
    /// One of the holders found the window enabled.
    disabled_by_us: bool,
}

/// Keeps one window disabled until it drops.
pub(crate) struct Shield {
    window: isize,
    set_enabled: SetEnabled,
    state: Arc<Mutex<Shielded>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shields {
    pub(crate) const fn new(set_enabled: SetEnabled) -> Self {
        Self {
            set_enabled,
            windows: Mutex::new(None),
        }
    }

    pub(crate) fn hold(&self, window: isize) -> Shield {
        let state = self.state(window);
        // Enabling a window waits for its thread, so only calls for the same
        // window wait for each other here, never those for another app.
        let mut shielded = lock(&state);
        shielded.holders += 1;
        shielded.disabled_by_us |= (self.set_enabled)(window, false);
        drop(shielded);
        Shield {
            window,
            set_enabled: self.set_enabled,
            state,
        }
    }

    fn state(&self, window: isize) -> Arc<Mutex<Shielded>> {
        let mut windows = lock(&self.windows);
        let windows = windows.get_or_insert_default();
        windows.retain(|_, state| state.strong_count() > 0);
        if let Some(state) = windows.get(&window).and_then(Weak::upgrade) {
            return state;
        }
        let state = Arc::default();
        windows.insert(window, Arc::downgrade(&state));
        state
    }
}

impl Drop for Shield {
    fn drop(&mut self) {
        let mut shielded = lock(&self.state);
        shielded.holders -= 1;
        if shielded.holders == 0 && std::mem::take(&mut shielded.disabled_by_us) {
            (self.set_enabled)(self.window, true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashSet;

    thread_local! {
        static DISABLED: RefCell<HashSet<isize>> = RefCell::default();
    }

    fn set_enabled(window: isize, enabled: bool) -> bool {
        DISABLED.with_borrow_mut(|disabled| {
            if enabled {
                !disabled.remove(&window)
            } else {
                disabled.insert(window)
            }
        })
    }

    fn enabled(window: isize) -> bool {
        DISABLED.with_borrow(|disabled| !disabled.contains(&window))
    }

    #[test]
    fn a_shield_disables_its_window_and_enables_it_again() {
        let shields = Shields::new(set_enabled);
        let shield = shields.hold(1);
        assert!(!enabled(1));
        assert!(enabled(2));
        drop(shield);
        assert!(enabled(1));
    }

    #[test]
    fn overlapping_shields_leave_the_window_enabled_in_either_order() {
        for first_out in [0, 1] {
            let shields = Shields::new(set_enabled);
            let mut held = vec![shields.hold(1), shields.hold(1)];
            drop(held.remove(first_out));
            assert!(!enabled(1), "the other shield still needs it disabled");
            drop(held);
            assert!(enabled(1), "shield {first_out} out first");
        }
    }

    #[test]
    fn a_window_its_app_enabled_during_the_call_stays_enabled() {
        let shields = Shields::new(set_enabled);
        set_enabled(1, false); // the app opened a modal dialog
        let shield = shields.hold(1);
        set_enabled(1, true); // the call closed it
        drop(shield);
        assert!(enabled(1));
    }

    #[test]
    fn a_window_its_app_keeps_disabled_stays_disabled() {
        let shields = Shields::new(set_enabled);
        set_enabled(1, false);
        drop(shields.hold(1));
        assert!(!enabled(1));
    }

    #[test]
    fn released_windows_are_forgotten() {
        let shields = Shields::new(set_enabled);
        for window in 1..100 {
            drop(shields.hold(window));
        }
        let _last = shields.hold(100);
        assert_eq!(lock(&shields.windows).as_ref().unwrap().len(), 1);
    }
}

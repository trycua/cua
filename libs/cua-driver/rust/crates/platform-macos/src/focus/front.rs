// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Who may move the front window on macOS.

use super::{focus_state, unpoisoned, FocusState, State};
use cua_driver_core::desktop_state::desktop;

/// One thread's exclusive right to move the foreground, for adapters whose
/// callers do not all come through a registry worker. Two activations at once
/// restore each other's "previous" front window mid-flight, so the second one
/// never sees its own window focused. A nested call on the holding thread
/// passes through.
pub struct Turn {
    pub nested: bool,
    focus: &'static FocusState,
}

impl Turn {
    /// Wait for the turn. Watchers armed before it, including the previous
    /// action's detached window watch, no longer undo an activation.
    pub fn take() -> Self {
        desktop().note_activation();
        Self::wait(focus_state())
    }

    fn wait(focus: &'static FocusState) -> Self {
        let me = Some(std::thread::current().id());
        let mut state = focus.lock();
        let nested = state.turn == me;
        if !nested {
            let taken = |state: &mut State| state.turn.is_some();
            state = unpoisoned(focus.changed.wait_while(state, taken));
            state.turn = me;
        }
        Self { nested, focus }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if !self.nested {
            self.focus.lock().turn = None;
            self.focus.changed.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn foreground_turns_serialize_across_threads_and_nest_on_one() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let focus: &'static FocusState = Box::leak(Box::default());
        let inside = std::sync::Arc::new(AtomicUsize::new(0));
        let max_inside = std::sync::Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let inside = inside.clone();
                let max_inside = max_inside.clone();
                std::thread::spawn(move || {
                    let _turn = Turn::wait(focus);
                    // A nested helper on the holding thread must not deadlock.
                    let nested = Turn::wait(focus);
                    assert!(nested.nested);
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
}

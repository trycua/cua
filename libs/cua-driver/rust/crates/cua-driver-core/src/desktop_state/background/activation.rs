// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Native notifications can arrive after a tool returns. An intentional
//! activation or evidence of a user switch retires the right to undo it
//! across all callbacks associated with that action.

use super::{desktop, BackgroundMachine, DesktopMode, Window};
use std::{
    sync::{atomic::Ordering, Arc, Mutex},
    time::Duration,
};

impl BackgroundMachine {
    pub fn activation(&self) -> u64 {
        self.activation.load(Ordering::SeqCst)
    }

    pub fn note_activation(&self) {
        // Activation can also come from a launch outside the input lane.
        // It cancels watches but cannot declare somebody else's loan drained.
        if let super::Isolation::Isolated(machine) = self.isolation() {
            machine.retire_watches();
        }
    }

    pub(super) fn retire_watches(&self) {
        self.activation.fetch_add(1, Ordering::SeqCst);
        self.end_detached();
    }
}

impl Window {
    /// Require a live owner match. A sibling or popup can legitimately
    /// gain focus and must be left alone.
    pub fn can_restore(self, prior: Self, active: Self) -> bool {
        self.pid != 0
            && self.id != 0
            && prior.pid != 0
            && prior.id != 0
            && prior.id != self.id
            && self == active
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Undo,
    Leave,
}

/// One action's right to undo activations, shared by all its leases and
/// loops.
#[derive(Clone, Debug)]
pub struct UndoWatch(Option<Arc<WatchState>>);

#[derive(Debug)]
struct WatchState {
    armed: u64,
    /// Set by the first Leave. A lock, so two watchers of one action that
    /// decide at once cannot see Undo after the other saw Leave.
    left: Mutex<bool>,
}

impl UndoWatch {
    pub fn arm() -> Self {
        if DesktopMode::foreground() {
            Self(None)
        } else {
            let hub = desktop();
            let epoch = hub.activation();
            hub.enter();
            Self::armed_at(epoch)
        }
    }

    fn armed_at(armed: u64) -> Self {
        Self(Some(Arc::new(WatchState {
            armed,
            left: Mutex::new(false),
        })))
    }

    /// Follow a late application activation only while this launch owns
    /// the handback. A successful one-shot restore or a user switch ends
    /// the watch. Some applications repeatedly raise on receiving files.
    pub async fn watch_launch(
        &self,
        delay: Duration,
        interval: Duration,
        limit: Duration,
        is_target: impl Fn() -> bool,
        user_switched: impl Fn() -> bool,
        mut restore: impl FnMut() -> bool,
    ) {
        if !self.is_armed() {
            return;
        }
        let start = tokio::time::Instant::now();
        let end = start + limit;
        let mut next = start + delay;
        while next <= end {
            if next > start {
                tokio::time::sleep_until(next).await;
            }
            if !self.is_armed() || tokio::time::Instant::now() > end {
                return;
            }
            if is_target() && (self.decide(&user_switched) == Decision::Leave || restore()) {
                return;
            }
            if interval.is_zero() || !self.is_armed() {
                return;
            }
            next = tokio::time::Instant::now() + interval;
        }
    }

    pub fn epoch(&self) -> u64 {
        self.0.as_ref().map_or(0, |w| w.armed)
    }

    /// Whether this watch may still undo: it has left nothing alone and the
    /// driver activated no app since it was armed.
    pub fn current(&self) -> bool {
        self.0.is_some() && self.epoch() == desktop().activation()
    }

    pub fn is_armed(&self) -> bool {
        self.current() && !self.has_left()
    }

    /// Leave every change alone from now on, as after a `Leave`.
    pub fn leave(&self) {
        if let Some(mut left) = self.left() {
            *left = true;
        }
    }

    /// Whether this watch has left a change alone.
    pub fn has_left(&self) -> bool {
        self.left().is_none_or(|left| *left)
    }

    fn left(&self) -> Option<std::sync::MutexGuard<'_, bool>> {
        Some(
            self.0
                .as_ref()?
                .left
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Whether the activation just observed may be undone. Call it only when
    /// there is one to undo: a `Leave` is final for this watch.
    pub fn decide(&self, user_switched: impl FnOnce() -> bool) -> Decision {
        self.decide_with(|| desktop().activation(), user_switched)
    }

    fn decide_with(&self, now: impl Fn() -> u64, user_switched: impl FnOnce() -> bool) -> Decision {
        let Some(mut left) = self.left() else {
            return Decision::Leave;
        };
        // An input probe can overlap another action taking ownership.
        if !*left && self.epoch() == now() && !user_switched() && self.epoch() == now() {
            Decision::Undo
        } else {
            *left = true;
            Decision::Leave
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_foreground_or_cancelled_launch_never_probes_or_restores() {
        let direct = DesktopMode::Foreground
            .scope(async { UndoWatch::arm() })
            .await;
        let cancelled = UndoWatch::arm();
        cancelled.leave();
        for watch in [direct, cancelled] {
            assert!(!watch.is_armed());
            watch
                .watch_launch(
                    Duration::ZERO,
                    Duration::from_millis(10),
                    Duration::from_secs(1),
                    || panic!("unexpected focus probe"),
                    || panic!("unexpected input probe"),
                    || panic!("unexpected focus handback"),
                )
                .await;
        }
    }

    #[test]
    fn an_activation_during_the_input_probe_cancels_the_restore() {
        let epoch = std::cell::Cell::new(7);
        let watch = UndoWatch::armed_at(epoch.get());
        assert_eq!(
            watch.decide_with(
                || epoch.get(),
                || {
                    epoch.set(8);
                    false
                }
            ),
            Decision::Leave
        );
        assert!(watch.has_left());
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

    #[test]
    fn a_watch_is_disarmed_once_it_leaves_a_change() {
        let armed = desktop().activation();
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
        let armed = desktop().activation();
        let watch = UndoWatch::armed_at(armed);
        assert_eq!(watch.decide_with(|| armed, || false), Decision::Undo);
        assert_eq!(watch.decide_with(|| armed, || false), Decision::Undo);
        // The driver activated an app since the watcher was armed.
        let watch = UndoWatch::armed_at(armed);
        assert_eq!(watch.decide_with(|| armed + 1, || false), Decision::Leave);
        // The user clicked or held a modifier just now.
        let watch = UndoWatch::armed_at(armed);
        assert_eq!(watch.decide_with(|| armed, || true), Decision::Leave);
    }

    /// The user switched to the target while one lease watched; a later check
    /// by another lease or loop of the same action, after the input is old,
    /// must not undo that switch.
    #[test]
    fn a_left_change_stays_left_for_the_whole_action() {
        let armed = desktop().activation();
        let watch = UndoWatch::armed_at(armed);
        let loop_after = watch.clone();
        assert_eq!(watch.decide_with(|| armed, || true), Decision::Leave);
        assert_eq!(loop_after.decide_with(|| armed, || false), Decision::Leave);
    }
}

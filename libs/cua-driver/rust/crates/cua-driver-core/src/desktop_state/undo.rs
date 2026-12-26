// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The right to undo what an app does while the driver works behind the user.
//! An app can raise or activate itself in answer to a background action, also
//! after the tool returned. One right per action covers all of it, and an
//! intentional activation or evidence of a user switch ends that right for
//! good. What to undo, and how, is each adapter's.

use super::{desktop, DesktopMode, DesktopState};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// One action's right to undo activations, shared by all its leases and
/// loops.
#[derive(Clone, Default)]
pub struct UndoWatch(Option<Arc<Right>>);

struct Right {
    desktop: &'static DesktopState,
    era: u64,
    left: AtomicBool,
}

impl UndoWatch {
    pub fn arm() -> Self {
        Self::arm_on(desktop)
    }

    /// Arm on another desktop than the process-wide one, for tests. A
    /// foreground request asks for none.
    pub fn arm_on(desktop: impl FnOnce() -> &'static DesktopState) -> Self {
        Self((!DesktopMode::foreground()).then(|| {
            let desktop = desktop();
            Arc::new(Right {
                desktop,
                era: desktop.enter(),
                left: AtomicBool::new(false),
            })
        }))
    }

    /// Both are the right of the same action.
    pub fn is(&self, other: &Self) -> bool {
        matches!((&self.0, &other.0), (Some(a), Some(b)) if Arc::ptr_eq(a, b))
    }

    /// The driver activated no app since this watch was armed.
    pub fn is_current(&self) -> bool {
        self.0.as_ref().is_some_and(|r| r.desktop.era() == r.era)
    }

    /// Whether this watch may still undo: it has left nothing alone and the
    /// driver activated no app since it was armed.
    pub fn is_armed(&self) -> bool {
        let kept = |right: &Arc<Right>| !right.left.load(Ordering::SeqCst);
        self.is_current() && self.0.as_ref().is_some_and(kept)
    }

    /// Leave every change alone from now on.
    pub fn leave(&self) {
        if let Some(right) = &self.0 {
            right.left.store(true, Ordering::SeqCst);
        }
    }

    /// Whether the activation just observed may be undone. Call it only when
    /// there is one to undo: a `false` is final for this watch.
    pub fn may_undo(&self, user_switched: impl FnOnce() -> bool) -> bool {
        // An input probe can overlap another action taking ownership, or a
        // second watcher of this action that leaves the change alone.
        let undo = self.is_armed() && !user_switched() && self.is_armed();
        if !undo {
            self.leave();
        }
        undo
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
        let start = tokio::time::Instant::now();
        let end = start + limit;
        let mut next = start + delay;
        while next <= end && self.is_armed() {
            tokio::time::sleep_until(next).await;
            if !self.is_armed() || tokio::time::Instant::now() > end {
                return;
            }
            if is_target() && (!self.may_undo(&user_switched) || restore()) {
                return;
            }
            if interval.is_zero() {
                return;
            }
            next = tokio::time::Instant::now() + interval;
        }
    }
}

/// How often a guard has undone a background target's raise or
/// self-activation since the process started. An action compares these before
/// and after to tell the caller that the user's window was disturbed and put
/// back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Undone {
    /// The target's window was raised over the user's window and put back.
    pub raises: u64,
    /// The target activated itself and the user's app was made active again.
    pub activations: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine() -> &'static DesktopState {
        Box::leak(Box::default())
    }

    /// A right on the shared desktop would end with another test's activation.
    fn armed(desktop: &'static DesktopState) -> UndoWatch {
        UndoWatch::arm_on(|| desktop)
    }

    #[tokio::test]
    async fn a_foreground_or_cancelled_launch_never_probes_or_restores() {
        let direct = DesktopMode::Foreground
            .scope(async { UndoWatch::arm() })
            .await;
        let cancelled = armed(machine());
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
        let desktop = machine();
        let watch = armed(desktop);
        let probe = || {
            desktop.note_activation();
            false
        };
        assert!(!watch.may_undo(probe) && !watch.is_armed());
    }

    #[test]
    fn an_undo_needs_its_own_era_and_no_user_input() {
        let desktop = machine();
        let watch = armed(desktop);
        assert!(watch.may_undo(|| false) && watch.may_undo(|| false));
        // The driver activated an app since the watch was armed, or handed the
        // desktop over. Isolation that starts again is another era.
        for leave in [false, true] {
            let watch = armed(desktop);
            desktop.end_era(leave);
            armed(desktop);
            assert!(!watch.may_undo(|| panic!("not asked")));
        }
    }

    /// The user switched to the target while one lease watched; a later check
    /// by another lease or loop of the same action, after the input is old,
    /// must not undo that switch.
    #[test]
    fn a_left_change_stays_left_for_the_whole_action() {
        let desktop = machine();
        let watch = armed(desktop);
        let loop_after = watch.clone();
        assert!(!watch.may_undo(|| true));
        assert!(!loop_after.may_undo(|| false) && !watch.is_armed());
        assert!(armed(desktop).is_armed(), "the next action's own right");
    }
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Transport-independent subscriptions. The desktop journal carries only
//! metadata. A frame travels exclusively on its authorized producer's feed.

use super::{Coverage, DesktopSnapshot, DesktopState, Event};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// A producer-owned immutable frame. Clones pin the same allocation (or
/// native buffer lease). No byte representation or transport is assumed.
/// Its sequence is local to this stream and grants no authority to act.
pub struct FrameHandle<T> {
    pub window: u64,
    pub sequence: u64,
    pub repaints: u64,
    pub at: Instant,
    pub payload: Arc<T>,
}

impl<T> Clone for FrameHandle<T> {
    fn clone(&self) -> Self {
        Self {
            payload: Arc::clone(&self.payload),
            ..*self
        }
    }
}

/// Latest metadata plus ordered structural events. Paint/cursor updates
/// coalesce. On overflow consumers must refresh from the snapshot.
pub struct DesktopUpdate {
    pub snapshot: DesktopSnapshot,
    pub changes: Option<Vec<Event>>,
}

pub struct DesktopWatch<'a> {
    desktop: &'a DesktopState,
    cursor: DesktopSnapshot,
}

impl DesktopState {
    pub fn subscribe(&self) -> DesktopWatch<'_> {
        DesktopWatch {
            desktop: self,
            cursor: self.snapshot(),
        }
    }

    /// Only the native callback for this particular subscription may mark
    /// its frames ready. A global paint for a reused id cannot wake it.
    pub fn surface(&'static self, window: u64) -> (Repaint, watch::Receiver<u64>) {
        let (frames, updates) = watch::channel(0);
        (
            Repaint {
                desktop: self,
                window,
                frames,
            },
            updates,
        )
    }
}

impl DesktopWatch<'_> {
    pub fn snapshot(&self) -> DesktopSnapshot {
        self.cursor
    }

    /// A structural wait ignores cursor and paint traffic. If the source
    /// cannot report every requested structural change, also wake after
    /// the supplied fallback interval. The deadline is fixed before waiting, even under repaint.
    pub async fn structure_changed(&mut self, needs: Coverage, fallback: Duration) {
        let before = self.cursor;
        let change = async { while self.changed().await.snapshot.epoch == before.epoch {} };
        if !needs.is_empty()
            && before.coverage.contains(needs)
            && Coverage::STRUCTURE.contains(needs)
        {
            change.await;
        } else {
            let _ = tokio::time::timeout(fallback, change).await;
        }
    }

    /// Cancel-safe. A subscriber never holds up the native event producer.
    pub async fn changed(&mut self) -> DesktopUpdate {
        loop {
            let changed = self.desktop.wake.notified();
            {
                let state = self.desktop.lock();
                if state.view.sequence != self.cursor.sequence {
                    let delta = state.view.epoch - self.cursor.epoch;
                    let changes = state
                        .changes
                        .len()
                        .checked_sub(delta as usize)
                        .map(|start| state.changes.range(start..).map(|&(_, _, e)| e).collect());
                    self.cursor = state.view;
                    return DesktopUpdate {
                        snapshot: state.view,
                        changes,
                    };
                }
            }
            changed.await;
        }
    }
}

/// The publishing half of one live surface, not a global frame cache.
#[derive(Clone)]
pub struct Repaint {
    desktop: &'static DesktopState,
    window: u64,
    frames: watch::Sender<u64>,
}

impl Repaint {
    pub fn publish(&self) {
        self.desktop.publish(Event::Paint(self.window));
        self.frames.send_modify(|n| *n += 1);
    }

    pub async fn closed(&self) {
        self.frames.closed().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop_state::{desktop, Window};

    #[tokio::test]
    async fn a_read_cannot_redirect_the_feeder_while_activation_is_starting() {
        let state = DesktopState::default();
        state.install(|_| panic!("changed an active subscription"));
        let _call = crate::tool::DesktopCall::acquire().await.unwrap();
        state.observe_target(Window { id: 3, pid: 4 });
    }

    #[test]
    fn only_a_new_paint_of_this_surface_or_an_owned_change_prompts_readback() {
        let state = DesktopState::default();
        let target = Window { id: 8, pid: 2 };
        state.publish(Event::Paint(8));
        let before = state.snapshot();
        let reaction = || state.reaction_since(before, target, std::time::Instant::now());
        assert!(!reaction());
        state.publish(Event::Cursor);
        state.publish(Event::Paint(9));
        state.publish(Event::Open(Window { id: 9, pid: 3 }));
        assert!(!reaction());
        state.publish(Event::Paint(8));
        assert!(reaction());
        let before = state.snapshot();
        state.publish(Event::Modal(Window { id: 10, pid: 2 }));
        assert!(state.reaction_since(before, target, std::time::Instant::now()));
    }

    #[tokio::test]
    async fn a_structural_wait_ignores_damage_and_observes_disconnect() {
        let state = DesktopState::default();
        state.publish(Event::Connected(Coverage::STRUCTURE));
        let mut watch = state.subscribe();
        state.publish(Event::Paint(7));
        state.publish(Event::Cursor);
        let wait = watch.structure_changed(Coverage::STRUCTURE, Duration::ZERO);
        tokio::pin!(wait);
        tokio::select! {
            biased;
            _ = &mut wait => panic!("paint or fallback woke a connected watch"),
            _ = tokio::task::yield_now() => {}
        }
        state.publish(Event::Disconnected);
        wait.await;
        assert!(state.snapshot().coverage.is_empty());
        let mut offline = state.subscribe();
        offline
            .structure_changed(Coverage::STRUCTURE, Duration::ZERO)
            .await;
    }

    #[tokio::test]
    async fn partial_stream_keeps_the_deadline_and_still_wakes_immediately_on_events() {
        for (available, needed) in [
            (Coverage::FOCUS, Coverage::WINDOWS),
            (
                Coverage::WINDOWS | Coverage::PAINT,
                Coverage::FOCUS | Coverage::WINDOWS,
            ),
            (Coverage::STRUCTURE - Coverage::MENU, Coverage::STRUCTURE),
            (Coverage::all(), Coverage::PAINT),
        ] {
            let state = DesktopState::default();
            state.publish(Event::Connected(available));
            let mut watch = state.subscribe();
            state.publish(Event::Paint(1));
            tokio::time::timeout(
                Duration::from_secs(1),
                watch.structure_changed(needed, Duration::ZERO),
            )
            .await
            .expect("uncovered events require a fallback");
            state.publish(Event::WindowList);
            tokio::time::timeout(
                Duration::from_secs(1),
                watch.structure_changed(needed, Duration::from_secs(60)),
            )
            .await
            .expect("events should still wake a fallback wait");
        }
    }

    #[tokio::test]
    async fn losing_coverage_retires_old_hints_and_wakes_a_covered_waiter() {
        let state = DesktopState::default();
        state.publish(Event::Connected(Coverage::STRUCTURE));
        let target = Window { id: 1, pid: 2 };
        state.publish(Event::Focus(target));
        state.publish(Event::Menu(target, true));
        let mut watch = state.subscribe();
        state.publish(Event::Connected(Coverage::LIFETIME));
        tokio::time::timeout(
            Duration::from_secs(1),
            watch.structure_changed(Coverage::FOCUS, Duration::from_secs(60)),
        )
        .await
        .unwrap();
        assert_eq!(watch.snapshot().focus, None);
        assert_eq!(watch.snapshot().menu, None);
    }

    #[tokio::test]
    async fn subscriptions_recover_after_overflow_and_coalesce_paint() {
        let state = DesktopState::default();
        let mut watch = state.subscribe();
        let focus = Event::Focus(Window { id: 1, pid: 2 });
        state.publish(focus);
        state.publish(Event::Cursor);
        state.publish(Event::Paint(1));
        let update = watch.changed().await;
        assert_eq!(update.changes, Some(vec![focus]));
        assert_eq!(update.snapshot.paint, Some((1, 3)));
        for _ in 0..129 {
            state.publish(focus);
        }
        let update = watch.changed().await;
        assert!(update.changes.is_none());
        assert_eq!(update.snapshot.focus_epoch, 130);
        state.publish(Event::Disconnected);
        assert_eq!(
            watch.changed().await.changes,
            Some(vec![Event::Disconnected])
        );
        assert!(watch.snapshot().focus.is_none());
    }

    #[test]
    fn a_destroy_without_a_pid_still_retires_the_matching_hints() {
        let state = DesktopState::default();
        let held = Window { id: 8, pid: 2 };
        state.publish(Event::Focus(held));
        state.publish(Event::Menu(held, true));
        state.publish(Event::Paint(held.id));
        let before = state.snapshot();
        state.publish(Event::Close(Window { id: 7, pid: 0 }));
        assert_eq!(state.snapshot().focus, Some(held));
        assert_eq!(state.snapshot().menu, Some(held));
        state.publish(Event::Close(Window { id: 8, pid: 0 }));
        let after = state.snapshot();
        assert!(after.focus.is_none() && after.menu.is_none() && after.paint.is_none());
        assert!(after.focus_epoch > before.focus_epoch);
    }

    #[test]
    fn a_late_close_cannot_erase_a_different_owner_of_the_same_id() {
        let state = DesktopState::default();
        let old = Window { id: 8, pid: 2 };
        let new = Window { id: 8, pid: 3 };
        state.publish(Event::Menu(old, true));
        state.publish(Event::Menu(new, true));
        state.publish(Event::Focus(new));
        state.publish(Event::Menu(old, false));
        state.publish(Event::Close(old));
        assert_eq!(state.snapshot().menu, Some(new));
        assert_eq!(state.snapshot().focus, Some(new));
        state.publish(Event::Menu(Window { id: 0, ..new }, false));
        state.publish(Event::Focus(Window::default()));
        assert!(state.snapshot().menu.is_none() && state.snapshot().focus.is_none());
    }

    #[tokio::test]
    async fn recycled_ids_do_not_route_frames_between_streams() {
        let (a, mut first) = desktop().surface(27);
        let (_b, second) = desktop().surface(27);
        a.publish();
        first.changed().await.unwrap();
        assert!(!second.has_changed().unwrap());
        drop(first);
        a.closed().await;
    }
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Transport-independent subscriptions. The desktop journal carries only
//! metadata. A frame travels exclusively on its authorized producer's feed.

use super::{BackgroundMachine, DesktopSnapshot, Event};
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
    desktop: &'a BackgroundMachine,
    cursor: DesktopSnapshot,
}

impl BackgroundMachine {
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

    /// A structural wait ignores cursor and paint traffic. On a desktop
    /// without native notifications, the caller supplies its fallback
    /// interval. The deadline is fixed before waiting, even under repaint.
    pub async fn structure_changed(&mut self, fallback: Duration) {
        let before = self.cursor;
        let change = async { while self.changed().await.snapshot.epoch == before.epoch {} };
        if before.connected {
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
    desktop: &'static BackgroundMachine,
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
        let state = BackgroundMachine::default();
        state.install(|_| panic!("changed an active subscription"));
        let _call = crate::tool::DesktopCall::acquire().await.unwrap();
        state.observe_target(Window { id: 3, pid: 4 });
    }

    #[test]
    fn only_a_new_paint_of_this_surface_or_an_owned_change_prompts_readback() {
        let state = BackgroundMachine::default();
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
        let state = BackgroundMachine::default();
        state.publish(Event::Connected);
        let mut watch = state.subscribe();
        state.publish(Event::Paint(7));
        state.publish(Event::Cursor);
        let wait = watch.structure_changed(Duration::ZERO);
        tokio::pin!(wait);
        tokio::select! {
            biased;
            _ = &mut wait => panic!("paint or fallback woke a connected watch"),
            _ = tokio::task::yield_now() => {}
        }
        state.publish(Event::Disconnected);
        wait.await;
        assert!(!state.snapshot().connected);
        let mut offline = state.subscribe();
        offline.structure_changed(Duration::ZERO).await;
    }

    #[tokio::test]
    async fn subscriptions_recover_after_overflow_and_coalesce_paint() {
        let state = BackgroundMachine::default();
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
        let state = BackgroundMachine::default();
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
        let state = BackgroundMachine::default();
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

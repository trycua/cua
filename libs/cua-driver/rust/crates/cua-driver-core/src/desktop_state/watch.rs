// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Transport-independent subscriptions. The desktop journal carries only
//! metadata. A frame travels exclusively on its authorized producer's feed.

use super::{DesktopSnapshot, DesktopState, Event};
use std::sync::Arc;
use std::time::Instant;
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

// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which Space uses this machine's network, as it is now.
//!
//! The SDK serves the hotspot over a socket that can close on its own (the
//! guest restarts, the Space goes away) and that its supervisor opens again.
//! So "we started one" is not "it is on": [`HotspotTracker`] keeps the Space
//! the user chose, and publishes what the runtime last said about it.

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use cua_spaces::Spaces;
use tokio::sync::{watch, Notify};

use crate::core::HotspotStatus;

/// How often a running hotspot is checked.
pub const POLL: Duration = Duration::from_secs(3);
/// The longest wait between checks of a hotspot that is down.
pub const POLL_DOWN_MAX: Duration = Duration::from_secs(30);
/// How long the Space may not answer before the hotspot counts as off.
const UNKNOWN_GRACE: Duration = Duration::from_secs(10);
/// Bounded wait for one check.
const PROBE_BUDGET: Duration = Duration::from_secs(5);

/// What one check found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Live {
    /// Served from here, and the Space has its half.
    Sharing,
    /// Not served from here, or the Space has no hotspot.
    Stopped,
    /// The Space did not answer.
    Unknown,
}

/// Asks the runtime about the hotspot of `id`.
pub async fn probe(spaces: &Spaces, id: &str) -> Live {
    match tokio::time::timeout(PROBE_BUDGET, spaces.hotspot_statuses(Some(id))).await {
        Ok(Ok(found)) => classify(&found),
        Ok(Err(_)) | Err(_) => Live::Unknown,
    }
}

fn classify(found: &[cua_spaces::hotspot::HotspotStatus]) -> Live {
    if found.iter().any(|s| s.served_here && s.state != "stopped") {
        Live::Sharing
    } else {
        Live::Stopped
    }
}

#[derive(Default)]
struct Tracked {
    space: Option<String>,
    /// Changes with every [`HotspotTracker::track`] and clear, so a check of
    /// an earlier hotspot says nothing about this one.
    epoch: u64,
    unknown_since: Option<Instant>,
}

/// The hotspot the user started and its published status.
pub struct HotspotTracker {
    tracked: Mutex<Tracked>,
    started: Notify,
    published: watch::Sender<HotspotStatus>,
}

impl Default for HotspotTracker {
    fn default() -> Self {
        Self {
            tracked: Mutex::default(),
            started: Notify::new(),
            published: watch::Sender::new(HotspotStatus::default()),
        }
    }
}

impl HotspotTracker {
    fn lock(&self) -> MutexGuard<'_, Tracked> {
        self.tracked.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Call with the lock held, so statuses are published in order.
    fn publish(&self, space: Option<&str>) {
        let next = HotspotStatus {
            active: space.is_some(),
            space_id: space.map(str::to_string),
        };
        self.published.send_if_modified(|now| {
            let changed = *now != next;
            *now = next;
            changed
        });
    }

    fn set(&self, tracked: &mut Tracked, space: Option<String>) {
        *tracked = Tracked {
            space,
            epoch: tracked.epoch + 1,
            unknown_since: None,
        };
        self.publish(tracked.space.as_deref());
    }

    /// A hotspot for `space` just started.
    pub fn track(&self, space: String) {
        self.set(&mut self.lock(), Some(space));
        self.started.notify_one();
    }

    /// The hotspot was stopped.
    pub fn clear(&self) {
        self.set(&mut self.lock(), None);
    }

    /// `space` is gone or off, and its hotspot with it.
    pub fn clear_space(&self, space: &str) {
        let mut tracked = self.lock();
        if tracked.space.as_deref() == Some(space) {
            self.set(&mut tracked, None);
        }
    }

    /// The Space to check, and the epoch [`Self::settle`] takes.
    pub fn tracked(&self) -> Option<(String, u64)> {
        let tracked = self.lock();
        tracked.space.clone().map(|space| (space, tracked.epoch))
    }

    /// Publishes what a check begun at `epoch` found. The Space stays
    /// tracked while its hotspot is down: the SDK may bring it back.
    pub fn settle(&self, epoch: u64, live: Live, now: Instant) {
        let mut tracked = self.lock();
        if tracked.epoch != epoch {
            return;
        }
        match live {
            Live::Sharing => {
                tracked.unknown_since = None;
                self.publish(tracked.space.as_deref());
            }
            Live::Stopped => {
                tracked.unknown_since = None;
                self.publish(None);
            }
            // One lost answer is not a stopped hotspot; silence is.
            Live::Unknown => {
                let since = *tracked.unknown_since.get_or_insert(now);
                if now.saturating_duration_since(since) >= UNKNOWN_GRACE {
                    self.publish(None);
                }
            }
        }
    }

    /// The last published status.
    pub fn status(&self) -> HotspotStatus {
        self.published.borrow().clone()
    }

    /// Follows the published status.
    pub fn subscribe(&self) -> watch::Receiver<HotspotStatus> {
        self.published.subscribe()
    }

    /// Returns once there is a hotspot to check.
    pub async fn wait_tracked(&self) {
        while self.lock().space.is_none() {
            self.started.notified().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(space: &str) -> HotspotStatus {
        HotspotStatus {
            active: true,
            space_id: Some(space.into()),
        }
    }

    fn reported(state: &str, served_here: bool) -> cua_spaces::hotspot::HotspotStatus {
        cua_spaces::hotspot::HotspotStatus {
            space: "local:a".into(),
            state: state.into(),
            hotspot_id: "h".into(),
            socks_address: "127.0.0.1:1080".into(),
            active_connections: 0,
            bytes_out: 0,
            bytes_in: 0,
            served_here,
        }
    }

    #[test]
    fn only_a_hotspot_served_here_is_sharing() {
        assert_eq!(classify(&[reported("active", true)]), Live::Sharing);
        assert_eq!(
            classify(&[reported("waiting_for_peer", true)]),
            Live::Sharing
        );
        assert_eq!(classify(&[reported("active", false)]), Live::Stopped);
        assert_eq!(classify(&[reported("stopped", true)]), Live::Stopped);
        assert_eq!(classify(&[]), Live::Stopped);
    }

    #[test]
    fn a_dropped_tunnel_reads_off_and_a_reattached_one_on() {
        let h = HotspotTracker::default();
        let mut changes = h.subscribe();
        h.track("local:a".into());
        assert_eq!(*changes.borrow_and_update(), on("local:a"));
        let (_, epoch) = h.tracked().unwrap();

        h.settle(epoch, Live::Stopped, Instant::now());
        assert!(changes.has_changed().unwrap(), "the UI is told");
        assert_eq!(*changes.borrow_and_update(), HotspotStatus::default());

        h.settle(epoch, Live::Stopped, Instant::now());
        assert!(!changes.has_changed().unwrap(), "only changes are told");

        h.settle(epoch, Live::Sharing, Instant::now());
        assert_eq!(h.status(), on("local:a"));
    }

    #[test]
    fn a_silent_space_reads_off_only_after_the_grace() {
        let h = HotspotTracker::default();
        h.track("local:a".into());
        let (_, epoch) = h.tracked().unwrap();
        let t0 = Instant::now();
        h.settle(epoch, Live::Unknown, t0);
        h.settle(epoch, Live::Unknown, t0 + UNKNOWN_GRACE / 2);
        assert_eq!(h.status(), on("local:a"));
        // An answer in between starts the grace over.
        h.settle(epoch, Live::Sharing, t0 + UNKNOWN_GRACE / 2);
        h.settle(epoch, Live::Unknown, t0 + UNKNOWN_GRACE);
        assert_eq!(h.status(), on("local:a"));
        h.settle(epoch, Live::Unknown, t0 + UNKNOWN_GRACE * 2);
        assert_eq!(h.status(), HotspotStatus::default());
    }

    #[test]
    fn a_late_check_never_overwrites_a_newer_hotspot() {
        let h = HotspotTracker::default();
        h.track("local:a".into());
        let (_, first) = h.tracked().unwrap();
        h.clear();
        h.settle(first, Live::Sharing, Instant::now());
        assert_eq!(h.status(), HotspotStatus::default());
        h.track("local:b".into());
        h.settle(first, Live::Stopped, Instant::now());
        assert_eq!(h.status(), on("local:b"));
        h.clear_space("local:a");
        assert_eq!(h.status(), on("local:b"));
        h.clear_space("local:b");
        assert!(h.tracked().is_none());
        assert_eq!(h.status(), HotspotStatus::default());
    }

    #[tokio::test]
    async fn the_monitor_wakes_when_a_hotspot_starts() {
        let h = HotspotTracker::default();
        tokio::join!(h.wait_tracked(), async { h.track("local:a".into()) });
        // Started and stopped before the monitor looked: it keeps waiting.
        h.track("local:a".into());
        h.clear();
        let waited = tokio::time::timeout(Duration::from_millis(50), h.wait_tracked()).await;
        assert!(waited.is_err());
    }
}

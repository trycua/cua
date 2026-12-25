// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Numeric handles for compositors that name surfaces with strings, and the
//! observations needed to recheck a listed handle on another connection.
//! Native numeric IDs pass through unchanged. No compositor or process I/O
//! runs under this lock.

use super::connection::Toplevel;
use crate::proc_fs::process_instance_id;
use crate::wlr_foreign_toplevel::{classify_pid_ownership, PidOwnership};
use crate::x11::WindowInfo;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::Instant;

// The namespace fits JSON integers and has a low word outside X11. It must
// also be disjoint from AT-SPI's (pid << 16 | ordinal).
pub(super) const EXT: u64 = (1 << 48) | 0xf000_0000;
const LAST_EXT: u64 = (1 << 48) | 0xffff_fffe;

#[derive(Default)]
struct Record {
    /// The ext-foreign-toplevel identifier this handle stands for.
    name: Option<String>,
    label: Option<ToplevelIdentity>,
    owner: Option<(u32, u64)>,
    origin: Option<(Instant, (i32, i32))>,
    seen: Option<Instant>,
}

#[derive(Default)]
pub(super) struct Windows {
    records: HashMap<u64, Record>,
    next_ext: u64,
}

pub(super) fn windows() -> MutexGuard<'static, Windows> {
    static WINDOWS: LazyLock<Mutex<Windows>> = LazyLock::new(Default::default);
    WINDOWS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Windows {
    fn observe(&mut self, id: u64) -> &mut Record {
        let record = self.records.entry(id).or_default();
        record.seen = Some(Instant::now());
        record
    }

    /// The handle of the ext toplevel `identifier`.
    pub(super) fn assign(&mut self, identifier: &str) -> anyhow::Result<u64> {
        let known = self
            .records
            .iter()
            .find_map(|(&id, record)| (record.name.as_deref() == Some(identifier)).then_some(id));
        let id = if let Some(id) = known {
            id
        } else {
            self.next_ext = self.next_ext.max(EXT);
            while self.next_ext <= LAST_EXT && self.records.contains_key(&self.next_ext) {
                self.next_ext += 1;
            }
            anyhow::ensure!(
                self.next_ext <= LAST_EXT,
                "Wayland window id space exhausted"
            );
            self.next_ext += 1;
            self.next_ext - 1
        };
        self.observe(id).name = Some(identifier.to_owned());
        Ok(id)
    }

    /// A partial or filtered listing cannot retire unseen surfaces. Complete
    /// snapshots drop closed handles without reusing a number. An overlapping
    /// snapshot that saw a surface more recently wins.
    pub(super) fn retire(&mut self, since: Instant) {
        self.records
            .retain(|_, entry| entry.name.is_none() || entry.seen >= Some(since));
    }

    pub(super) fn ext(&self, id: u64) -> Option<String> {
        self.records.get(&id)?.name.clone()
    }

    pub(super) fn label(&self, id: u64) -> Option<ToplevelIdentity> {
        self.records.get(&id)?.label.clone()
    }

    pub(super) fn name(&mut self, id: u64, title: &str, app_id: &str) {
        self.observe(id).label = Some(ToplevelIdentity {
            title: title.into(),
            app_id: app_id.into(),
        });
    }

    pub(super) fn owner(&self, id: u64) -> Option<(u32, u64)> {
        self.records.get(&id)?.owner
    }

    pub(super) fn list(&mut self, id: u64, owner: Option<(u32, u64)>) {
        let record = self.observe(id);
        if owner != record.owner {
            record.origin = None;
        }
        record.owner = owner;
    }

    fn retire_numeric(&mut self, since: Instant, live: &HashMap<u32, Option<u64>>) {
        // A hidden window may reappear. Its observation is useful only while
        // the original process is alive. Named handles have their own snapshot.
        self.records.retain(|_, r| {
            r.name.is_some()
                || r.seen >= Some(since)
                || r.owner
                    .is_some_and(|(pid, start)| live.get(&pid) == Some(&Some(start)))
        });
    }

    pub(super) fn remember_origins(&mut self, list: &[WindowInfo]) {
        for w in list {
            let Some(entry) = self.records.get_mut(&w.xid) else {
                continue;
            };
            if (w.x, w.y) != (0, 0) && entry.owner.is_some_and(|(pid, _)| w.pid == Some(pid)) {
                entry.origin = Some((Instant::now(), (w.x, w.y)));
            }
        }
    }

    pub(super) fn origin(&self, owner: (u32, u64)) -> Option<(i32, i32)> {
        self.records
            .values()
            .filter(|r| r.owner == Some(owner))
            .filter_map(|r| r.origin)
            .max_by_key(|(time, _)| *time)
            .map(|(_, point)| point)
    }
}

pub(super) fn remember_listed_windows(list: &[WindowInfo], full_since: Option<Instant>) {
    let mut live: HashMap<_, _> = list
        .iter()
        .filter_map(|w| w.pid.map(|pid| (pid, None)))
        .collect();
    if full_since.is_some() {
        live.extend(
            windows()
                .records
                .values()
                .filter(|r| r.name.is_none())
                .filter_map(|r| r.owner.map(|(pid, _)| (pid, None))),
        );
    }
    for (&pid, start) in &mut live {
        *start = process_instance_id(pid);
    }
    let mut ids = windows();
    for w in list {
        ids.list(
            w.xid,
            w.pid.and_then(|pid| live[&pid].map(|start| (pid, start))),
        );
    }
    if let Some(since) = full_since {
        ids.retire_numeric(since, &live);
    }
}

pub(super) fn listed_pid_ownership(pid: u32, id: u64) -> PidOwnership {
    let owner = windows().owner(id);
    classify_pid_ownership(pid, owner, process_instance_id)
}

pub fn window_was_listed_for_pid(pid: u32, id: u64) -> bool {
    listed_pid_ownership(pid, id) == PidOwnership::Verified
}

/// An unknown position must not displace its application's last observed
/// frame. Compositor geometry always takes precedence at lookup.
pub fn remember_observed_window_origins(list: &[WindowInfo]) {
    windows().remember_origins(list);
}

pub fn observed_window_origin(pid: u32) -> Option<(i32, i32)> {
    let start = process_instance_id(pid)?;
    windows().origin((pid, start))
}

#[derive(Clone, Debug)]
pub(super) struct ToplevelIdentity {
    pub(super) title: String,
    pub(super) app_id: String,
}

pub(super) fn remember_identity(id: u64, toplevel: &Toplevel) {
    windows().name(id, &toplevel.title, &toplevel.app_id);
}

pub(super) fn identity_for(id: u64) -> Option<ToplevelIdentity> {
    windows().label(id).or_else(|| {
        crate::atspi::list_windows(None)
            .into_iter()
            .find(|window| window.xid == id || u64::from(window.xid as u32) == id)
            .map(|window| ToplevelIdentity {
                title: window.title,
                app_id: window.app_name,
            })
    })
}

#[cfg(test)]
mod tests {
    use super::super::windows::tests::window;
    use super::*;

    #[test]
    fn handles_are_stable_disjoint_and_never_reassigned_after_close() {
        let mut ids = Windows::default();
        let first = ids.assign("a").unwrap();
        let second = ids.assign("b").unwrap();
        assert_ne!(first, second);
        assert_eq!(ids.ext(first).as_deref(), Some("a"));
        assert_eq!(ids.ext(second).as_deref(), Some("b"));
        assert!(first > crate::atspi::native::accessibility_window_id(u32::MAX, 0xffff));
        assert!(first < 1 << 53);
        assert_eq!(first as u32, 0xf000_0000);
        for other in [0, 0xdfff_ffff, 0xf000_0000, u64::MAX] {
            assert!(ids.ext(other).is_none());
        }
        let snapshot = Instant::now();
        assert_eq!(ids.assign("b").unwrap(), second);
        ids.retire(snapshot);
        assert!(ids.ext(first).is_none());
        assert_eq!(ids.ext(second).as_deref(), Some("b"));
        assert_ne!(ids.assign("a").unwrap(), first);
    }

    #[test]
    fn a_full_listing_retires_dead_owners_and_preserves_overlapping_and_hidden_windows() {
        let mut ids = Windows::default();
        for pid in 1..=3 {
            ids.list(pid as u64, Some((pid, 10)));
        }
        let named = ids.assign("surface").unwrap();
        let snapshot = Instant::now();
        ids.list(4, Some((4, 10)));
        ids.retire_numeric(
            snapshot,
            &HashMap::from([(1, Some(10)), (2, Some(11)), (3, None)]),
        );
        assert_eq!(ids.owner(1), Some((1, 10)));
        assert_eq!(ids.owner(2), None);
        assert_eq!(ids.owner(3), None);
        assert_eq!(ids.owner(4), Some((4, 10)));
        assert!(ids.ext(named).is_some());
    }

    #[test]
    fn occupied_and_exhausted_slots_are_never_aliased() {
        let mut ids = Windows::default();
        ids.list(EXT, Some((10, 1000)));
        assert_eq!(ids.assign("next").unwrap(), EXT + 1);
        ids.next_ext = LAST_EXT;
        assert_eq!(ids.assign("last").unwrap(), LAST_EXT);
        assert!(ids.assign("exhausted").is_err());
        ids.list(123, Some((10, 1000)));
        ids.list(EXT, Some((20, 2000)));
        assert_eq!(ids.owner(EXT), Some((20, 2000)));
        ids.list(EXT, None);
        assert_eq!(ids.owner(EXT), None);
        assert_eq!(ids.owner(123), Some((10, 1000)));
    }

    #[test]
    fn zero_geometry_does_not_replace_a_real_observed_origin() {
        let pid = u32::MAX - 17;
        let mut observed = window(0x100_0001, Some(pid), "Observed");
        observed.x = 120;
        observed.y = 80;
        let mut ids = Windows::default();
        ids.list(observed.xid, Some((pid, 1)));
        ids.remember_origins(&[observed]);
        assert_eq!(ids.origin((pid, 1)), Some((120, 80)));

        ids.remember_origins(&[window(0x100_0001, Some(pid), "Unknown")]);
        assert_eq!(ids.origin((pid, 2)), None);
        assert_eq!(ids.origin((pid, 1)), Some((120, 80)));
    }

    #[test]
    fn listed_wayland_identity_remains_valid_when_current_enumeration_hides_it() {
        let pid = std::process::id();
        let window_id = 0x000f_2962_0001;
        assert!(!window_was_listed_for_pid(pid, window_id));

        remember_listed_windows(
            &[WindowInfo {
                xid: window_id,
                pid: Some(pid),
                app_name: String::new(),
                title: String::new(),
                is_on_screen: false,
                z_index: None,
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            }],
            None,
        );

        assert!(window_was_listed_for_pid(pid, window_id));
        assert!(!window_was_listed_for_pid(pid + 1, window_id));
        assert!(!window_was_listed_for_pid(pid, window_id + 1));
    }

    #[test]
    fn remember_listed_windows_replaces_stale_owner_and_verifies_live_pid() {
        let pid = std::process::id();
        let window_id = 0x000f_6711_0001_u64;
        let prior_pid = u32::MAX - 1;
        windows().list(window_id, Some((prior_pid, 42)));
        remember_listed_windows(
            &[WindowInfo {
                xid: window_id,
                pid: Some(pid),
                app_name: "chromium".into(),
                title: "New Tab [chromium]".into(),
                is_on_screen: true,
                z_index: None,
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            }],
            None,
        );
        assert!(window_was_listed_for_pid(pid, window_id));
        assert_eq!(windows().owner(window_id).unwrap().0, pid);
        assert_eq!(listed_pid_ownership(pid, window_id), PidOwnership::Verified);
        assert_eq!(
            listed_pid_ownership(u32::MAX, window_id),
            PidOwnership::Mismatch {
                owner_pid: Some(pid),
            }
        );

        // When a later listing reports pid=None for the same window, evict it.
        remember_listed_windows(
            &[WindowInfo {
                xid: window_id,
                pid: None,
                app_name: "chromium".into(),
                title: "New Tab [chromium]".into(),
                is_on_screen: true,
                z_index: None,
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            }],
            None,
        );
        assert!(!window_was_listed_for_pid(pid, window_id));
        assert_eq!(listed_pid_ownership(pid, window_id), PidOwnership::Unknown);
    }
}

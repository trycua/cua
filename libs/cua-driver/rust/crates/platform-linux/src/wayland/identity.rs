// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Numeric handles for compositors that name surfaces with strings, and the
//! observations needed to recheck a listed handle on another connection.
//! Native numeric IDs pass through unchanged. No compositor or process I/O
//! runs under this lock.

use super::window_tree;
use crate::proc_fs::process_instance_id;
use crate::routes::Backend;
use crate::wlr_foreign_toplevel::{classify_pid_ownership, PidOwnership};
use crate::x11::WindowInfo;
use cua_driver_core::window_target::WindowOwnerLookup;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::Instant;

// Both namespaces fit JSON integers and have a low word outside X11.
// Ext must also be disjoint from AT-SPI's (pid << 16 | ordinal).
const KWIN: u64 = 0xe000_0000;
pub(super) const EXT: u64 = (1 << 48) | 0xf000_0000;
const LAST_EXT: u64 = (1 << 48) | 0xffff_fffe;

#[derive(Clone)]
pub(super) struct PopupRecord {
    pub owner: String,
    pub pid: u32,
}

#[derive(Clone)]
pub(super) enum Source {
    Ext,
    KwinNative,
    KwinX11,
    KwinPopup(PopupRecord),
}

impl Source {
    pub(super) fn kwin(native: bool) -> Self {
        if native {
            Self::KwinNative
        } else {
            Self::KwinX11
        }
    }

    fn backend(&self) -> Backend {
        match self {
            Self::Ext => Backend::Ext,
            _ => Backend::KWin,
        }
    }

    pub(super) fn popup(&self) -> Option<&PopupRecord> {
        match self {
            Self::KwinPopup(popup) => Some(popup),
            _ => None,
        }
    }
}

#[derive(Default)]
struct Record {
    name: Option<(String, Source)>,
    label: Option<ToplevelIdentity>,
    owner: Option<(u32, u64)>,
    origin: Option<(Instant, (i32, i32))>,
    seen: Option<Instant>,
}

#[derive(Default)]
pub(super) struct Windows {
    records: HashMap<u64, Record>,
    next_ext: u64,
    next_kwin: u64,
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

    fn find(&self, name: &str, backend: Backend) -> Option<u64> {
        self.records.iter().find_map(|(&id, record)| {
            let (stored, source) = record.name.as_ref()?;
            let matches = source.backend() == backend
                && match source {
                    Source::Ext => name == stored,
                    _ => super::kwin_capture::same_uuid(stored, name),
                };
            matches.then_some(id)
        })
    }

    pub(super) fn assign(&mut self, name: &str, source: Source) -> anyhow::Result<u64> {
        let backend = source.backend();
        let id = if let Some(id) = self.find(name, backend) {
            id
        } else {
            let (next, start, end) = if backend == Backend::Ext {
                (&mut self.next_ext, EXT, LAST_EXT)
            } else {
                (&mut self.next_kwin, KWIN, 0xefff_ffff)
            };
            *next = (*next).max(start);
            while *next <= end && self.records.contains_key(next) {
                *next += 1;
            }
            anyhow::ensure!(*next <= end, "Wayland window id space exhausted");
            *next += 1;
            *next - 1
        };
        self.observe(id).name = Some((name.to_owned(), source));
        Ok(id)
    }

    /// A partial or filtered listing cannot retire unseen surfaces. Complete
    /// snapshots drop closed handles without reusing a number. An overlapping
    /// snapshot that saw a surface more recently wins.
    pub(super) fn retire(&mut self, backend: Backend, since: Instant) {
        self.records.retain(|_, entry| match &entry.name {
            Some((_, source)) if source.backend() == backend => entry.seen >= Some(since),
            _ => true,
        });
    }

    pub(super) fn ext(&self, id: u64) -> Option<String> {
        match self.records.get(&id)?.name.as_ref()? {
            (name, Source::Ext) => Some(name.clone()),
            _ => None,
        }
    }

    pub(super) fn kwin(&self, id: u64) -> Option<(&str, &Source)> {
        let (name, source) = self.records.get(&id)?.name.as_ref()?;
        (source.backend() == Backend::KWin).then_some((name, source))
    }

    pub(super) fn kwin_id(&self, uuid: &str) -> Option<u64> {
        self.find(uuid, Backend::KWin)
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
            if (w.x, w.y) != (0, 0)
                && entry.owner.is_some_and(|(pid, _)| w.pid == Some(pid))
                && !matches!(entry.name, Some((_, Source::KwinPopup(_))))
            {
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
                .filter_map(|r| r.owner.map(|(pid, _)| (pid, None))),
        );
    }
    for (&pid, start) in &mut live {
        *start = process_instance_id(pid);
    }
    let mut ids = windows();
    for w in list {
        // An unfiltered foreign-toplevel list can omit the PID that a
        // process-specific AT-SPI lookup established for the same window.
        let owner = match w.pid.filter(|&pid| pid != 0) {
            Some(pid) => live[&pid].map(|start| (pid, start)),
            None if full_since.is_some() => ids
                .owner(w.xid)
                .filter(|(pid, start)| live.get(pid) == Some(&Some(*start))),
            None => None,
        };
        ids.list(w.xid, owner);
    }
    if let Some(since) = full_since {
        ids.retire_numeric(since, &live);
    }
}

pub(super) fn listed_pid_ownership(pid: u32, id: u64) -> PidOwnership {
    let owner = windows().owner(id);
    classify_pid_ownership(pid, owner, process_instance_id)
}

/// A PID-less record is usable immediately. A recorded PID must still
/// identify the process seen when the window was listed.
pub(crate) fn listed_window_owner(id: u64) -> Option<WindowOwnerLookup> {
    let Some((pid, _)) = windows().records.get(&id)?.owner else {
        return Some(WindowOwnerLookup::Unattributed);
    };
    window_was_listed_for_pid(pid, id).then_some(WindowOwnerLookup::Owned(pid))
}

pub fn window_was_listed_for_pid(pid: u32, id: u64) -> bool {
    listed_pid_ownership(pid, id) == PidOwnership::Verified
}

/// `windows` without the popups a compositor listed: a menu or tooltip belongs to a window and is
/// never the one a caller means by naming only its application.
pub(crate) fn without_popups(mut windows: Vec<WindowInfo>) -> Vec<WindowInfo> {
    let ids = self::windows();
    windows.retain(|w| !matches!(ids.kwin(w.xid), Some((_, Source::KwinPopup(_)))));
    windows
}

/// A popup or unknown position must not displace its application's last
/// observed frame. Compositor geometry always takes precedence at lookup.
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

impl ToplevelIdentity {
    /// The first window with this title, else the first with this app id; with
    /// `sole`, only when no other window shares that title or app id. An empty
    /// one names no window. `names` reads a window's title and app id.
    pub(super) fn find<'a, T>(
        &self,
        windows: impl Iterator<Item = &'a T> + Clone,
        names: fn(&T) -> (&str, &str),
        sole: bool,
    ) -> Option<&'a T> {
        let pick = |named: &dyn Fn(&T) -> bool| {
            let mut matches = windows.clone().filter(|window| named(window));
            let first = matches.next()?;
            (!sole || matches.next().is_none()).then_some(first)
        };
        pick(&|window| !self.title.is_empty() && names(window).0 == self.title)
            .or_else(|| pick(&|window| !self.app_id.is_empty() && names(window).1 == self.app_id))
    }
}

pub(super) fn identity_for(id: u64) -> Option<ToplevelIdentity> {
    let label = windows().label(id);
    label
        .or_else(|| {
            window_tree::by_id(id).map(|window| ToplevelIdentity {
                title: window.title,
                app_id: window.app_id,
            })
        })
        .or_else(|| {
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
    use super::super::kwin_capture;
    use super::super::windows::tests::window;
    use super::*;

    #[test]
    fn handles_are_stable_disjoint_and_never_reassigned_after_close() {
        let mut ids = Windows::default();
        let kwin = Source::KwinNative;
        let first = ids.assign("a", Source::Ext).unwrap();
        let second = ids.assign("b", Source::Ext).unwrap();
        let plasma = ids.assign("{a}", kwin.clone()).unwrap();
        assert_ne!(first, second);
        assert_eq!(ids.assign("a", kwin).unwrap(), plasma);
        assert_eq!(ids.ext(first).as_deref(), Some("a"));
        assert_eq!(ids.ext(second).as_deref(), Some("b"));
        assert_eq!(ids.ext(plasma), None);
        assert!(ids.kwin(first).is_none());
        assert!(matches!(ids.kwin(plasma).unwrap().1, Source::KwinNative));
        assert_eq!(ids.kwin_id("{a}"), Some(plasma));
        assert!(first > crate::atspi::native::accessibility_window_id(u32::MAX, 0xffff));
        assert!(first < 1 << 53);
        assert_eq!(first as u32, 0xf000_0000);
        for other in [0, 0xdfff_ffff, 0xf000_0000, u64::MAX] {
            assert!(ids.kwin(other).is_none() && ids.ext(other).is_none());
        }
        let snapshot = Instant::now();
        assert_eq!(ids.assign("b", Source::Ext).unwrap(), second);
        ids.retire(Backend::Ext, snapshot);
        assert!(ids.ext(first).is_none());
        assert!(ids.kwin(plasma).is_some());
        assert_eq!(ids.ext(second).as_deref(), Some("b"));
        assert_ne!(ids.assign("a", Source::Ext).unwrap(), first);
    }

    #[test]
    fn a_full_listing_retires_dead_owners_and_preserves_overlapping_and_hidden_windows() {
        let mut ids = Windows::default();
        for pid in 1..=3 {
            ids.list(pid as u64, Some((pid, 10)));
        }
        let named = ids.assign("surface", Source::Ext).unwrap();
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
        assert_eq!(ids.assign("next", Source::Ext).unwrap(), EXT + 1);
        ids.next_ext = LAST_EXT;
        assert_eq!(ids.assign("last", Source::Ext).unwrap(), LAST_EXT);
        assert!(ids.assign("exhausted", Source::Ext).is_err());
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
    fn a_kwin_popup_does_not_replace_its_window_s_observed_origin() {
        let pid = u32::MAX - 18;
        let mut parent = window(0x100_0002, Some(pid), "Parent");
        (parent.x, parent.y) = (120, 80);
        let popup = kwin_capture::register_popup("origin-popup", "main");
        let mut popup = window(popup, Some(pid), "Popup of Parent");
        (popup.x, popup.y) = (300, 200);
        let mut ids = windows();
        ids.list(parent.xid, Some((pid, 1)));
        ids.list(popup.xid, Some((pid, 1)));
        ids.remember_origins(&[parent, popup]);
        assert_eq!(ids.origin((pid, 1)), Some((120, 80)));
    }

    #[test]
    fn action_ownership_reuses_live_and_unattributed_records_without_listing() {
        use crate::window_target::wayland_window_owner_from_listing as lookup;
        use WindowOwnerLookup::{Owned, Unattributed};

        let pid = std::process::id();
        let id = 0x000f_2929_0001;
        remember_listed_windows(
            &[
                window(id, Some(pid), "known"),
                window(id + 1, None, "unknown"),
            ],
            None,
        );
        let no_listing = |_| panic!("a recorded window should not need compositor IPC");
        assert_eq!(lookup(id, Some(pid), no_listing), Owned(pid));
        assert_eq!(lookup(id + 1, Some(pid), no_listing), Unattributed);

        // Without an expected PID only the current inventory may infer an owner.
        assert_eq!(
            lookup(id, None, |filter| {
                assert_eq!(filter, None);
                Ok(vec![window(id, Some(9), "replacement")])
            }),
            Owned(9)
        );
    }

    #[test]
    fn a_full_inventory_can_hide_a_filtered_window_or_omit_its_pid() {
        use crate::window_target::wayland_window_owner_from_listing as lookup;
        use WindowOwnerLookup::{NotFound, Owned, Unattributed};

        // A complete inventory retires other numeric records in the process.
        if std::env::var_os("CUA_TEST_CHILD").is_none() {
            let name = "wayland::identity::tests::a_full_inventory_can_hide_a_filtered_window_or_omit_its_pid";
            let dir = tempfile::tempdir().unwrap();
            crate::test_env::assert_passes(&mut crate::test_env::child(name, dir.path()));
            return;
        }
        let pid = std::process::id();
        let id = 0x000f_2929_0003;
        let found = lookup(id, Some(pid), |filter| {
            assert_eq!(filter, Some(pid));
            let windows = vec![window(id, Some(pid), "fallback")];
            remember_listed_windows(&windows, None);
            Ok(windows)
        });
        assert_eq!(found, Owned(pid));
        for listing in [vec![], vec![window(id, None, "fallback")]] {
            remember_listed_windows(&listing, Some(Instant::now()));
            assert_eq!(
                lookup(id, Some(pid), |_| panic!("second action re-listed")),
                Owned(pid)
            );
        }
        let mut filters = vec![];
        let found = lookup(id, Some(pid + 1), |filter| {
            filters.push(filter);
            remember_listed_windows(&[], filter.is_none().then(Instant::now));
            Ok(vec![])
        });
        assert_eq!(filters, [Some(pid + 1), None]);
        assert_eq!(found, Owned(pid));

        // Stale instance IDs cannot prove ownership or bypass a fresh listing.
        windows().list(id, Some((pid, u64::MAX)));
        assert_eq!(lookup(id, Some(pid), |_| Ok(vec![])), NotFound);
        remember_listed_windows(&[window(id, None, "new")], Some(Instant::now()));
        assert_eq!(
            lookup(id, Some(pid), |_| panic!("PID-less window re-listed")),
            Unattributed
        );
        remember_listed_windows(&[], Some(Instant::now()));
        assert_eq!(lookup(id, Some(pid), |_| Ok(vec![])), NotFound);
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

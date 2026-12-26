// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure X11 MPX master-pair and uinput-slave pooling decisions.
//!
//! In default pooling mode, XInput2 master pairs stay alive for the X server's
//! lifetime so releasing a session never issues a master removal (which crashes
//! Qt 6.5+ clients via QTBUG-146876). Pairing that with a process-local pool of
//! idle, healthy uinput slave devices avoids destroying and recreating kernel
//! input devices or emitting `XIChangeHierarchy` slave-attach events across
//! sequential sessions and idle timeouts inside a long-lived driver daemon.
//!
//! Kept free of X11 and evdev I/O so every invariant is unit-tested on every
//! host, not only on Linux.

/// Suffix appended to a base name for a virtual pointer's uinput slave.
pub(crate) const UINPUT_POINTER_SUFFIX: &str = " uinput pointer";
/// Suffix appended to a base name for a virtual keyboard's uinput slave.
pub(crate) const UINPUT_KEYBOARD_SUFFIX: &str = " uinput keyboard";
/// Longest slave suffix, so fallback base names never truncate past the evdev
/// 78-byte limit when forming either slave name.
pub(crate) const MAX_UINPUT_SLAVE_SUFFIX_LEN: usize =
    if UINPUT_POINTER_SUFFIX.len() > UINPUT_KEYBOARD_SUFFIX.len() {
        UINPUT_POINTER_SUFFIX.len()
    } else {
        UINPUT_KEYBOARD_SUFFIX.len()
    };

/// Snapshot of one XInput2 device returned by `XIQueryDevice`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct XiDevice {
    pub device_id: i32,
    pub use_: i32,
    pub attachment: i32,
    pub enabled: bool,
    pub name: String,
}

/// An idle uinput slave kept open by this process for reuse by a later session.
#[derive(Debug)]
pub(crate) struct ParkedSlave<T> {
    pub slave_id: i32,
    pub device_name: String,
    pub device: T,
}

/// Process-local pool of healthy, idle uinput slaves (pointer or keyboard).
///
/// Entries are validated against a fresh `XIQueryDevice` snapshot by
/// `(device_id, use_, enabled, name)` before reuse. Stale entries (for example
/// after an X server restart, external device disable, or device-id reuse) are
/// dropped immediately so their file descriptors close.
#[derive(Debug)]
pub(crate) struct SlavePool<T> {
    entries: Vec<ParkedSlave<T>>,
}

impl<T> Default for SlavePool<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> SlavePool<T> {
    pub(crate) const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn push(&mut self, entry: ParkedSlave<T>) {
        self.entries.push(entry);
    }

    fn prune(&mut self, devices: &[XiDevice], expected_use: i32) {
        self.entries.retain(|entry| {
            live_attachment(devices, entry.slave_id, expected_use, &entry.device_name).is_some()
        });
    }

    /// Prune stale entries and return the distinct master device ids currently
    /// hosting the remaining live slaves, in entry order.
    pub(crate) fn live_attachments(&mut self, devices: &[XiDevice], expected_use: i32) -> Vec<i32> {
        self.prune(devices, expected_use);
        let mut attachments = Vec::new();
        for entry in &self.entries {
            if let Some(attachment) =
                live_attachment(devices, entry.slave_id, expected_use, &entry.device_name)
            {
                if !attachments.contains(&attachment) {
                    attachments.push(attachment);
                }
            }
        }
        attachments
    }

    /// Prune stale entries and remove one live slave, preferring one already
    /// attached to `preferred_master` so reuse needs no `XIAttachSlave`.
    /// Returns the removed slave and its current master `attachment`.
    pub(crate) fn take_matching(
        &mut self,
        devices: &[XiDevice],
        expected_use: i32,
        preferred_master: i32,
    ) -> Option<(ParkedSlave<T>, i32)> {
        self.prune(devices, expected_use);
        if self.entries.is_empty() {
            return None;
        }
        let index = self
            .entries
            .iter()
            .position(|entry| {
                live_attachment(devices, entry.slave_id, expected_use, &entry.device_name)
                    == Some(preferred_master)
            })
            .unwrap_or(0);
        let entry = self.entries.remove(index);
        let attachment =
            live_attachment(devices, entry.slave_id, expected_use, &entry.device_name)?;
        Some((entry, attachment))
    }
}

fn live_attachment(
    devices: &[XiDevice],
    slave_id: i32,
    expected_use: i32,
    device_name: &str,
) -> Option<i32> {
    devices
        .iter()
        .find(|device| {
            device.device_id == slave_id
                && device.use_ == expected_use
                && device.enabled
                && device.name == device_name
        })
        .map(|device| device.attachment)
}

/// Tie-breaker when selecting among already-claimable pooled XI2 master pairs.
///
/// Preferences never reject a claimable pair in favor of creating a new master.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PairPreference<'a> {
    Any,
    /// Prefer a claimable master pointer whose id is listed (for example one
    /// already hosting a parked uinput pointer from this process).
    Prefer(&'a [i32]),
    /// Prefer a claimable master pointer whose id is not listed (for example a
    /// slave-less hover master leaving a pointer-hosting pair for clicks).
    Avoid(&'a [i32]),
}

/// Choose the index of the best candidate in `claimable`, or `None` when empty.
pub(crate) fn pick_claimable_pair(
    claimable: &[i32],
    preference: PairPreference<'_>,
) -> Option<usize> {
    if claimable.is_empty() {
        return None;
    }
    match preference {
        PairPreference::Any => Some(0),
        PairPreference::Prefer(ids) => claimable
            .iter()
            .position(|pointer_id| ids.contains(pointer_id))
            .or(Some(0)),
        PairPreference::Avoid(ids) => claimable
            .iter()
            .position(|pointer_id| !ids.contains(pointer_id))
            .or(Some(0)),
    }
}

/// Whether a released uinput slave may be parked for reuse instead of closed.
///
/// Only clean devices whose master is still live in pooling mode may stay open.
/// In removal mode, or when the master vanished externally, or when a button or
/// modifier is still held, closing the fd lets the kernel discard stuck state
/// and prevents leaving an orphaned slave on the virtual core master.
pub(crate) fn should_park_uinput(pool_mode: bool, master_live: bool, input_idle: bool) -> bool {
    pool_mode && master_live && input_idle
}

/// Whether a reused slave must be moved onto `target_master` via `XIAttachSlave`.
pub(crate) fn needs_reattach(current_attachment: i32, target_master: i32) -> bool {
    current_attachment != target_master
}

/// Refusal reason when MPX/uinput creation is blocked on the current desktop.
pub(crate) fn unsafe_hotplug_refusal(
    unsafe_hotplug_session: bool,
    recovery: &str,
) -> Option<String> {
    unsafe_hotplug_session.then(|| format!("disabled on KDE Plasma or Cinnamon X11; {recovery}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    const SLAVE_POINTER: i32 = 3;
    const SLAVE_KEYBOARD: i32 = 4;

    struct TrackedDevice {
        tag: &'static str,
        drops: Arc<AtomicUsize>,
    }

    impl Drop for TrackedDevice {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn tracked(tag: &'static str, drops: &Arc<AtomicUsize>) -> TrackedDevice {
        TrackedDevice {
            tag,
            drops: drops.clone(),
        }
    }

    fn xi_device(device_id: i32, use_: i32, attachment: i32, name: &str) -> XiDevice {
        XiDevice {
            device_id,
            use_,
            attachment,
            enabled: true,
            name: name.to_owned(),
        }
    }

    #[test]
    fn slave_pool_reuses_live_slave_and_prefers_matching_master() {
        let drops = Arc::new(AtomicUsize::new(0));
        let mut pool = SlavePool::new();
        assert!(pool.is_empty());
        pool.push(ParkedSlave {
            slave_id: 15,
            device_name: "CUA ptr-1 uinput pointer".into(),
            device: tracked("ptr-1", &drops),
        });
        pool.push(ParkedSlave {
            slave_id: 21,
            device_name: "CUA ptr-2 uinput pointer".into(),
            device: tracked("ptr-2", &drops),
        });
        let devices = vec![
            xi_device(15, SLAVE_POINTER, 16, "CUA ptr-1 uinput pointer"),
            xi_device(21, SLAVE_POINTER, 22, "CUA ptr-2 uinput pointer"),
        ];

        let (taken, attachment) = pool
            .take_matching(&devices, SLAVE_POINTER, 22)
            .expect("matching slave");
        assert_eq!(taken.device.tag, "ptr-2");
        assert_eq!(attachment, 22);
        assert!(!needs_reattach(attachment, 22));
        assert_eq!(drops.load(Ordering::SeqCst), 0);

        let (fallback, attachment) = pool
            .take_matching(&devices, SLAVE_POINTER, 99)
            .expect("remaining live slave");
        assert_eq!(fallback.device.tag, "ptr-1");
        assert_eq!(attachment, 16);
        assert!(needs_reattach(attachment, 99));
        assert!(pool.is_empty());
    }

    #[test]
    fn slave_pool_prunes_and_drops_missing_disabled_wrong_use_and_renamed_entries() {
        let drops = Arc::new(AtomicUsize::new(0));
        let mut pool = SlavePool::new();
        for (slave_id, name, tag) in [
            (10, "missing", "missing"),
            (11, "disabled", "disabled"),
            (12, "wrong-use", "wrong-use"),
            (13, "old-name", "reused-id"),
            (14, "healthy", "healthy"),
        ] {
            pool.push(ParkedSlave {
                slave_id,
                device_name: name.into(),
                device: tracked(tag, &drops),
            });
        }
        let devices = vec![
            XiDevice {
                enabled: false,
                ..xi_device(11, SLAVE_POINTER, 16, "disabled")
            },
            xi_device(12, SLAVE_KEYBOARD, 17, "wrong-use"),
            xi_device(13, SLAVE_POINTER, 16, "some-other-mouse"),
            xi_device(14, SLAVE_POINTER, 16, "healthy"),
        ];

        let (taken, attachment) = pool
            .take_matching(&devices, SLAVE_POINTER, 16)
            .expect("only the matching enabled pointer survives");
        assert_eq!(taken.device.tag, "healthy");
        assert_eq!(attachment, 16);
        assert_eq!(drops.load(Ordering::SeqCst), 4);
        assert!(pool.is_empty());
    }

    #[test]
    fn live_attachments_prunes_dead_entries_and_deduplicates_in_order() {
        let drops = Arc::new(AtomicUsize::new(0));
        let mut pool = SlavePool::new();
        pool.push(ParkedSlave {
            slave_id: 10,
            device_name: "p1".into(),
            device: tracked("p1", &drops),
        });
        pool.push(ParkedSlave {
            slave_id: 11,
            device_name: "gone".into(),
            device: tracked("gone", &drops),
        });
        pool.push(ParkedSlave {
            slave_id: 12,
            device_name: "p2".into(),
            device: tracked("p2", &drops),
        });
        pool.push(ParkedSlave {
            slave_id: 13,
            device_name: "p3".into(),
            device: tracked("p3", &drops),
        });
        let devices = vec![
            xi_device(10, SLAVE_POINTER, 20, "p1"),
            xi_device(12, SLAVE_POINTER, 20, "p2"),
            xi_device(13, SLAVE_POINTER, 30, "p3"),
        ];

        assert_eq!(pool.live_attachments(&devices, SLAVE_POINTER), vec![20, 30]);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn pick_claimable_pair_respects_preferences_without_rejecting_last_free_pair() {
        assert_eq!(pick_claimable_pair(&[], PairPreference::Any), None);
        assert_eq!(
            pick_claimable_pair(&[], PairPreference::Prefer(&[16])),
            None
        );
        assert_eq!(pick_claimable_pair(&[], PairPreference::Avoid(&[16])), None);

        assert_eq!(pick_claimable_pair(&[16, 20], PairPreference::Any), Some(0));
        assert_eq!(
            pick_claimable_pair(&[16, 20], PairPreference::Prefer(&[20])),
            Some(1)
        );
        assert_eq!(
            pick_claimable_pair(&[16, 20], PairPreference::Prefer(&[99, 20])),
            Some(1)
        );
        assert_eq!(
            pick_claimable_pair(&[16, 20], PairPreference::Prefer(&[99])),
            Some(0)
        );
        assert_eq!(
            pick_claimable_pair(&[16, 20], PairPreference::Avoid(&[16])),
            Some(1)
        );
        // Never decline the only free pair; callers must reuse it instead of
        // calling XIAddMaster.
        assert_eq!(
            pick_claimable_pair(&[16], PairPreference::Avoid(&[16])),
            Some(0)
        );
    }

    #[test]
    fn hover_before_click_in_next_session_keeps_click_slave_on_its_master() {
        let mut pool = SlavePool::new();
        pool.push(ParkedSlave {
            slave_id: 15,
            device_name: "CUA ptr uinput pointer".into(),
            device: (),
        });
        let devices = vec![xi_device(15, SLAVE_POINTER, 16, "CUA ptr uinput pointer")];
        let mut free_masters = vec![16, 20]; // 16 = prior click pair, 20 = prior hover pair

        let parked = pool.live_attachments(&devices, SLAVE_POINTER);
        let hover_idx = pick_claimable_pair(&free_masters, PairPreference::Avoid(&parked))
            .expect("hover picks a free pair");
        let hover_master = free_masters.remove(hover_idx);
        assert_eq!(hover_master, 20);

        let click_idx = pick_claimable_pair(&free_masters, PairPreference::Prefer(&parked))
            .expect("click picks its prior pair");
        let click_master = free_masters.remove(click_idx);
        assert_eq!(click_master, 16);

        let (_, attachment) = pool
            .take_matching(&devices, SLAVE_POINTER, click_master)
            .expect("reuses parked pointer");
        assert!(!needs_reattach(attachment, click_master));
    }

    #[test]
    fn should_park_uinput_requires_pool_mode_live_master_and_idle_input() {
        assert!(should_park_uinput(true, true, true));
        assert!(!should_park_uinput(false, true, true));
        assert!(!should_park_uinput(true, false, true));
        assert!(!should_park_uinput(true, true, false));
        assert!(!should_park_uinput(false, false, false));
    }

    #[test]
    fn max_uinput_slave_suffix_len_covers_both_pointer_and_keyboard() {
        let suffixes = [UINPUT_POINTER_SUFFIX, UINPUT_KEYBOARD_SUFFIX];
        let longest = suffixes.iter().map(|suffix| suffix.len()).max().unwrap();
        assert_eq!(MAX_UINPUT_SLAVE_SUFFIX_LEN, longest);
        assert_eq!(MAX_UINPUT_SLAVE_SUFFIX_LEN, 16);
    }

    #[test]
    fn unsafe_hotplug_refusal_formats_only_when_blocked() {
        assert_eq!(unsafe_hotplug_refusal(false, "retry"), None);
        assert_eq!(
            unsafe_hotplug_refusal(true, "retry with delivery_mode='foreground'").as_deref(),
            Some("disabled on KDE Plasma or Cinnamon X11; retry with delivery_mode='foreground'")
        );
        assert_eq!(
            unsafe_hotplug_refusal(true, "use scope='desktop' with dwell_ms").as_deref(),
            Some("disabled on KDE Plasma or Cinnamon X11; use scope='desktop' with dwell_ms")
        );
    }
}

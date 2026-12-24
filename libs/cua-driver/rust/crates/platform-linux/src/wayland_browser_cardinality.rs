// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure generic-Wayland foreign-toplevel browser cardinality rules.
//!
//! Compositors exposing `zwlr_foreign_toplevel_manager_v1` or
//! `ext_foreign_toplevel_list_v1` without a compositor-specific IPC adapter
//! (such as `labwc` and other generic wlroots compositors) list all mapped
//! top-level windows but omit client PIDs. This module pairs the unfiltered
//! native toplevel list with the full AT-SPI window list and decides whether a
//! requested `window_id` is provably the only native top-level window of `pid`.
//!
//! Kept free of Wayland, D-Bus, and `/proc` I/O so its unit tests run on every
//! host, not only on Linux.

/// One non-closed native toplevel from `zwlr_foreign_toplevel_manager_v1` or
/// `ext_foreign_toplevel_list_v1`, with its undecorated title and `app_id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ForeignToplevel {
    pub xid: u64,
    pub app_id: String,
    pub title: String,
}

/// One top-level window record reported by AT-SPI with its D-Bus-verified PID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AtspiWindow {
    pub pid: Option<u32>,
    pub app_name: String,
    pub title: String,
}

/// Complete, unfiltered snapshot of a generic Wayland foreign-toplevel listing
/// paired with the full AT-SPI top-level window listing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct GenericToplevelSnapshot {
    pub toplevels: Vec<ForeignToplevel>,
    pub atspi_windows: Vec<AtspiWindow>,
}

/// Raw native toplevel enumeration result prior to AT-SPI enrichment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RawToplevelListing {
    pub toplevels: Vec<ForeignToplevel>,
    pub complete: bool,
}

/// Outcome of querying one generic Wayland foreign-toplevel protocol.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ToplevelProbe {
    /// Protocol responded with a listing (possibly empty or incomplete).
    Listing(RawToplevelListing),
    /// Protocol exists, or could exist, but lacks a required companion global
    /// (such as per-toplevel capture globals) for this tier.
    NotApplicable,
    /// Protocol itself is not advertised by the compositor.
    Unsupported,
    /// Protocol query failed (connection, I/O, or roundtrip error).
    Failed,
}

/// Select the active generic Wayland foreign-toplevel listing in the same
/// provider priority order as `wayland::list_windows_checked_with_note`
/// (`ext` capturable -> `wlr` -> `ext` plain), returning `None` when neither
/// protocol is supported (never trusting AT-SPI-only enumeration) or when a
/// query fails or returns an incomplete snapshot.
pub(crate) fn select_generic_toplevels(
    ext_capturable: impl FnOnce() -> ToplevelProbe,
    wlr: impl FnOnce() -> ToplevelProbe,
    ext_plain: impl FnOnce() -> ToplevelProbe,
) -> Option<Vec<ForeignToplevel>> {
    let mut ext_capture_empty = false;
    match ext_capturable() {
        ToplevelProbe::Listing(raw) if !raw.complete => return None,
        ToplevelProbe::Listing(raw) if !raw.toplevels.is_empty() => return Some(raw.toplevels),
        ToplevelProbe::Listing(_) => ext_capture_empty = true,
        ToplevelProbe::NotApplicable | ToplevelProbe::Unsupported => {}
        ToplevelProbe::Failed => return None,
    }

    match wlr() {
        ToplevelProbe::Listing(raw) if !raw.complete => None,
        ToplevelProbe::Listing(raw) if !raw.toplevels.is_empty() => Some(raw.toplevels),
        ToplevelProbe::Listing(_) => {
            if ext_capture_empty {
                return Some(Vec::new());
            }
            match ext_plain() {
                ToplevelProbe::Listing(raw) if raw.complete => Some(raw.toplevels),
                ToplevelProbe::Unsupported => Some(Vec::new()),
                ToplevelProbe::Listing(_)
                | ToplevelProbe::NotApplicable
                | ToplevelProbe::Failed => None,
            }
        }
        ToplevelProbe::Unsupported | ToplevelProbe::NotApplicable => {
            if ext_capture_empty {
                return Some(Vec::new());
            }
            match ext_plain() {
                ToplevelProbe::Listing(raw) if raw.complete => Some(raw.toplevels),
                ToplevelProbe::Listing(_)
                | ToplevelProbe::NotApplicable
                | ToplevelProbe::Unsupported
                | ToplevelProbe::Failed => None,
            }
        }
        ToplevelProbe::Failed => None,
    }
}

/// Decide whether `window_id` is provably the only native top-level window
/// owned by `pid` from a generic Wayland foreign-toplevel snapshot.
///
/// Returns:
/// - `Some(true)` only when enumeration succeeded and was complete, `window_id`
///   appears exactly once, `pid` has a single unambiguous match to `window_id`,
///   and every other native toplevel is either unambiguously owned by another
///   PID or has a non-empty, unrelated `app_id` with no title collision.
/// - `Some(false)` when `pid` or `window_id` is zero, `window_id` is absent or
///   duplicated, `window_id` is owned by another PID, or `pid` owns more than
///   one window.
/// - `None` when enumeration is unavailable/incomplete or ownership of the
///   target or another potentially related toplevel cannot be disambiguated.
pub(crate) fn is_only_exact_native_window(
    pid: u32,
    window_id: u64,
    snapshot: Option<&GenericToplevelSnapshot>,
    is_chromium_app: impl Fn(&str) -> bool,
) -> Option<bool> {
    let snapshot = snapshot?;
    if pid == 0 || window_id == 0 {
        return Some(false);
    }

    let mut matching_targets = snapshot
        .toplevels
        .iter()
        .enumerate()
        .filter(|(_, toplevel)| toplevel.xid == window_id);
    let Some((target_index, target)) = matching_targets.next() else {
        return Some(false);
    };
    if matching_targets.next().is_some() {
        return Some(false);
    }

    let pid_atspi_count = snapshot
        .atspi_windows
        .iter()
        .filter(|window| window.pid == Some(pid))
        .count();
    if pid_atspi_count > 1 {
        return Some(false);
    }

    let paired = pair_toplevel_indices(&snapshot.toplevels, &snapshot.atspi_windows);
    let target_atspi = paired[target_index].map(|index| &snapshot.atspi_windows[index]);
    match target_atspi.and_then(valid_pid) {
        Some(owner_pid) if owner_pid == pid => {}
        Some(_) => return Some(false),
        None => return None,
    }

    let target_atspi_app_name = target_atspi
        .map(|window| window.app_name.as_str())
        .filter(|name| !name.is_empty());
    let target_atspi_title = target_atspi
        .map(|window| window.title.as_str())
        .filter(|title| !title.is_empty());
    let target_is_chromium =
        is_chromium_app(&target.app_id) || target_atspi_app_name.is_some_and(&is_chromium_app);

    let mut has_ambiguous_other = false;
    for (index, other) in snapshot.toplevels.iter().enumerate() {
        if index == target_index {
            continue;
        }
        match paired[index]
            .map(|atspi_index| &snapshot.atspi_windows[atspi_index])
            .and_then(valid_pid)
        {
            Some(owner_pid) if owner_pid == pid => return Some(false),
            Some(_) => {}
            None => {
                if unattributed_could_belong_to_target(
                    target,
                    target_atspi_app_name,
                    target_atspi_title,
                    target_is_chromium,
                    other,
                    &is_chromium_app,
                ) {
                    has_ambiguous_other = true;
                }
            }
        }
    }

    if has_ambiguous_other {
        return None;
    }
    Some(true)
}

fn valid_pid(window: &AtspiWindow) -> Option<u32> {
    window.pid.filter(|&pid| pid != 0)
}

fn sole_index<T>(items: &[T], predicate: impl Fn(&T) -> bool) -> Option<usize> {
    let mut matches = items.iter().enumerate().filter(|(_, item)| predicate(item));
    let (index, _) = matches.next()?;
    matches.next().is_none().then_some(index)
}

/// Pair each native toplevel with at most one AT-SPI window using global
/// uniqueness across both lists so an earlier claim never masks ambiguity.
/// Pass 1 pairs unique exact titles; pass 2 pairs unique exact `app_id ==
/// app_name` values so exact title matches always win regardless of order.
fn pair_toplevel_indices(
    toplevels: &[ForeignToplevel],
    atspi_windows: &[AtspiWindow],
) -> Vec<Option<usize>> {
    let mut paired = vec![None; toplevels.len()];
    let mut claimed = vec![false; atspi_windows.len()];

    for (index, toplevel) in toplevels.iter().enumerate() {
        if toplevel.title.is_empty() {
            continue;
        }
        let native_unique = toplevels
            .iter()
            .filter(|other| other.title == toplevel.title)
            .count()
            == 1;
        if !native_unique {
            continue;
        }
        if let Some(atspi_index) =
            sole_index(atspi_windows, |window| window.title == toplevel.title)
        {
            if !claimed[atspi_index] {
                claimed[atspi_index] = true;
                paired[index] = Some(atspi_index);
            }
        }
    }

    for (index, toplevel) in toplevels.iter().enumerate() {
        if paired[index].is_some() || toplevel.app_id.is_empty() {
            continue;
        }
        let native_unique = toplevels
            .iter()
            .filter(|other| other.app_id == toplevel.app_id)
            .count()
            == 1;
        if !native_unique {
            continue;
        }
        if let Some(atspi_index) =
            sole_index(atspi_windows, |window| window.app_name == toplevel.app_id)
        {
            if !claimed[atspi_index] {
                claimed[atspi_index] = true;
                paired[index] = Some(atspi_index);
            }
        }
    }

    paired
}

fn is_chromium_pwa_app_id(app_id: &str) -> bool {
    app_id.len() > 4
        && app_id
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("crx_"))
}

fn unattributed_could_belong_to_target(
    target: &ForeignToplevel,
    target_atspi_app_name: Option<&str>,
    target_atspi_title: Option<&str>,
    target_is_chromium: bool,
    other: &ForeignToplevel,
    is_chromium_app: &impl Fn(&str) -> bool,
) -> bool {
    if target.app_id.is_empty() || other.app_id.is_empty() {
        return true;
    }
    if other.app_id.eq_ignore_ascii_case(&target.app_id) {
        return true;
    }
    if target_atspi_app_name.is_some_and(|name| other.app_id.eq_ignore_ascii_case(name)) {
        return true;
    }
    if target_is_chromium
        && (is_chromium_app(&other.app_id) || is_chromium_pwa_app_id(&other.app_id))
    {
        return true;
    }
    !other.title.is_empty()
        && (other.title == target.title || target_atspi_title == Some(other.title.as_str()))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    fn toplevel(xid: u64, app_id: &str, title: &str) -> ForeignToplevel {
        ForeignToplevel {
            xid,
            app_id: app_id.to_owned(),
            title: title.to_owned(),
        }
    }

    fn atspi(pid: Option<u32>, app_name: &str, title: &str) -> AtspiWindow {
        AtspiWindow {
            pid,
            app_name: app_name.to_owned(),
            title: title.to_owned(),
        }
    }

    fn test_is_chromium(name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        lower
            .split(|ch: char| !ch.is_ascii_alphanumeric())
            .any(|token| {
                matches!(
                    token,
                    "chrome" | "chromium" | "electron" | "brave" | "msedge" | "browserclaw"
                )
            })
    }

    fn check(pid: u32, window_id: u64, snapshot: Option<&GenericToplevelSnapshot>) -> Option<bool> {
        is_only_exact_native_window(pid, window_id, snapshot, test_is_chromium)
    }

    fn raw(toplevels: Vec<ForeignToplevel>, complete: bool) -> RawToplevelListing {
        RawToplevelListing {
            toplevels,
            complete,
        }
    }

    #[test]
    fn single_window_upgrades_for_wlr_and_ext_ids() {
        let wlr_id = 0xFF00_0000;
        let wlr_snap = GenericToplevelSnapshot {
            toplevels: vec![toplevel(wlr_id, "chromium", "新标签页 - Chromium")],
            atspi_windows: vec![atspi(Some(707), "chromium", "新标签页 - Chromium")],
        };
        assert_eq!(check(707, wlr_id, Some(&wlr_snap)), Some(true));

        let ext_id = (1u64 << 48) | 0xF000_0000;
        let ext_snap = GenericToplevelSnapshot {
            toplevels: vec![toplevel(ext_id, "chromium", "Example - Chromium")],
            atspi_windows: vec![atspi(Some(707), "chromium", "Example - Chromium")],
        };
        assert_eq!(check(707, ext_id, Some(&ext_snap)), Some(true));
    }

    #[test]
    fn single_window_pairs_by_unique_app_id_or_unique_title() {
        let lagged_title = GenericToplevelSnapshot {
            toplevels: vec![toplevel(0xFF00_0000, "chromium", "Loading - Chromium")],
            atspi_windows: vec![atspi(Some(707), "chromium", "New Tab - Chromium")],
        };
        assert_eq!(check(707, 0xFF00_0000, Some(&lagged_title)), Some(true));

        let chrome_alias = GenericToplevelSnapshot {
            toplevels: vec![toplevel(0xFF00_0000, "google-chrome", "Docs - Chrome")],
            atspi_windows: vec![atspi(Some(707), "chrome", "Docs - Chrome")],
        };
        assert_eq!(check(707, 0xFF00_0000, Some(&chrome_alias)), Some(true));

        let electron_alias = GenericToplevelSnapshot {
            toplevels: vec![toplevel(0xFF00_0000, "SampleHarness", "Workbench")],
            atspi_windows: vec![atspi(Some(707), "electron", "Workbench")],
        };
        assert_eq!(check(707, 0xFF00_0000, Some(&electron_alias)), Some(true));
    }

    #[test]
    fn unrelated_or_separately_owned_windows_allow_single_window_upgrade() {
        let with_attributed_editor = GenericToplevelSnapshot {
            toplevels: vec![
                toplevel(0xFF00_0000, "org.gnome.TextEditor", "notes.txt"),
                toplevel(0xFF00_0001, "chromium", "Docs - Chromium"),
            ],
            atspi_windows: vec![
                atspi(Some(500), "org.gnome.TextEditor", "notes.txt"),
                atspi(Some(707), "chromium", "Docs - Chromium"),
            ],
        };
        assert_eq!(
            check(707, 0xFF00_0001, Some(&with_attributed_editor)),
            Some(true)
        );

        let with_unattributed_terminal = GenericToplevelSnapshot {
            toplevels: vec![
                toplevel(0xFF00_0000, "foot", "shell"),
                toplevel(0xFF00_0001, "firefox", "Release Notes"),
                toplevel(0xFF00_0002, "chromium", "Docs - Chromium"),
            ],
            atspi_windows: vec![atspi(Some(707), "chromium", "Docs - Chromium")],
        };
        assert_eq!(
            check(707, 0xFF00_0002, Some(&with_unattributed_terminal)),
            Some(true)
        );

        let with_separate_chromium_pid = GenericToplevelSnapshot {
            toplevels: vec![
                toplevel(0xFF00_0000, "chromium", "Profile A - Chromium"),
                toplevel(0xFF00_0001, "chromium", "Profile B - Chromium"),
            ],
            atspi_windows: vec![
                atspi(Some(707), "chromium", "Profile A - Chromium"),
                atspi(Some(808), "chromium", "Profile B - Chromium"),
            ],
        };
        assert_eq!(
            check(707, 0xFF00_0000, Some(&with_separate_chromium_pid)),
            Some(true)
        );
    }

    #[test]
    fn multiple_windows_for_same_pid_return_some_false() {
        let distinct_titles = GenericToplevelSnapshot {
            toplevels: vec![
                toplevel(0xFF00_0000, "chromium", "Page A - Chromium"),
                toplevel(0xFF00_0001, "chromium", "Page B - Chromium"),
            ],
            atspi_windows: vec![
                atspi(Some(707), "chromium", "Page A - Chromium"),
                atspi(Some(707), "chromium", "Page B - Chromium"),
            ],
        };
        assert_eq!(check(707, 0xFF00_0000, Some(&distinct_titles)), Some(false));

        let identical_titles = GenericToplevelSnapshot {
            toplevels: vec![
                toplevel(0xFF00_0000, "chromium", "New Tab - Chromium"),
                toplevel(0xFF00_0001, "chromium", "New Tab - Chromium"),
            ],
            atspi_windows: vec![
                atspi(Some(707), "chromium", "New Tab - Chromium"),
                atspi(Some(707), "chromium", "New Tab - Chromium"),
            ],
        };
        assert_eq!(
            check(707, 0xFF00_0000, Some(&identical_titles)),
            Some(false)
        );

        let extra_atspi_frame = GenericToplevelSnapshot {
            toplevels: vec![toplevel(0xFF00_0000, "chromium", "Page A - Chromium")],
            atspi_windows: vec![
                atspi(Some(707), "chromium", "Page A - Chromium"),
                atspi(Some(707), "chromium", "Open File"),
            ],
        };
        assert_eq!(
            check(707, 0xFF00_0000, Some(&extra_atspi_frame)),
            Some(false)
        );
    }

    #[test]
    fn zero_mismatched_duplicate_or_other_pid_windows_return_some_false() {
        let empty = GenericToplevelSnapshot {
            toplevels: Vec::new(),
            atspi_windows: vec![atspi(Some(707), "chromium", "Stale - Chromium")],
        };
        assert_eq!(check(707, 0xFF00_0000, Some(&empty)), Some(false));

        let single = GenericToplevelSnapshot {
            toplevels: vec![toplevel(0xFF00_0000, "chromium", "Docs - Chromium")],
            atspi_windows: vec![atspi(Some(707), "chromium", "Docs - Chromium")],
        };
        assert_eq!(check(707, 0xFF00_0001, Some(&single)), Some(false));
        assert_eq!(check(808, 0xFF00_0000, Some(&single)), Some(false));
        assert_eq!(check(0, 0xFF00_0000, Some(&single)), Some(false));
        assert_eq!(check(707, 0, Some(&single)), Some(false));

        let duplicate_xid = GenericToplevelSnapshot {
            toplevels: vec![
                toplevel(0xFF00_0000, "chromium", "Docs - Chromium"),
                toplevel(0xFF00_0000, "chromium", "Docs - Chromium"),
            ],
            atspi_windows: vec![atspi(Some(707), "chromium", "Docs - Chromium")],
        };
        assert_eq!(check(707, 0xFF00_0000, Some(&duplicate_xid)), Some(false));
    }

    #[test]
    fn unattributed_or_ambiguous_windows_return_none() {
        assert_eq!(check(707, 0xFF00_0000, None), None);

        for other in [
            toplevel(0xFF00_0001, "chromium", "Incognito - Chromium"),
            toplevel(0xFF00_0001, "Chromium", "Second - Chromium"),
            toplevel(0xFF00_0001, "chrome-abcdef1234-Default", "Mail"),
            toplevel(0xFF00_0001, "crx_abcdef1234", "Mail"),
            toplevel(0xFF00_0001, "google-chrome", "Other Browser"),
            toplevel(0xFF00_0001, "", "Untitled"),
            toplevel(0xFF00_0001, "foot", "Docs - Chromium"),
        ] {
            let snap = GenericToplevelSnapshot {
                toplevels: vec![toplevel(0xFF00_0000, "chromium", "Docs - Chromium"), other],
                atspi_windows: vec![atspi(Some(707), "chromium", "Docs - Chromium")],
            };
            assert_eq!(check(707, 0xFF00_0000, Some(&snap)), None);
        }

        let target_empty_app_id = GenericToplevelSnapshot {
            toplevels: vec![
                toplevel(0xFF00_0000, "", "Docs - Chromium"),
                toplevel(0xFF00_0001, "foot", "shell"),
            ],
            atspi_windows: vec![atspi(Some(707), "chromium", "Docs - Chromium")],
        };
        assert_eq!(check(707, 0xFF00_0000, Some(&target_empty_app_id)), None);

        let target_empty_app_id_with_known_other = GenericToplevelSnapshot {
            toplevels: vec![
                toplevel(0xFF00_0000, "", "Docs - Chromium"),
                toplevel(0xFF00_0001, "foot", "shell"),
            ],
            atspi_windows: vec![
                atspi(Some(707), "chromium", "Docs - Chromium"),
                atspi(Some(500), "foot", "shell"),
            ],
        };
        assert_eq!(
            check(
                707,
                0xFF00_0000,
                Some(&target_empty_app_id_with_known_other)
            ),
            Some(true)
        );

        let same_title_two_pids = GenericToplevelSnapshot {
            toplevels: vec![
                toplevel(0xFF00_0000, "chromium", "New Tab - Chromium"),
                toplevel(0xFF00_0001, "chromium", "New Tab - Chromium"),
            ],
            atspi_windows: vec![
                atspi(Some(707), "chromium", "New Tab - Chromium"),
                atspi(Some(808), "chromium", "New Tab - Chromium"),
            ],
        };
        assert_eq!(check(707, 0xFF00_0000, Some(&same_title_two_pids)), None);

        let one_native_two_atspi_pids = GenericToplevelSnapshot {
            toplevels: vec![toplevel(0xFF00_0000, "chromium", "New Tab - Chromium")],
            atspi_windows: vec![
                atspi(Some(707), "chromium", "New Tab - Chromium"),
                atspi(Some(808), "chromium", "New Tab - Chromium"),
            ],
        };
        assert_eq!(
            check(707, 0xFF00_0000, Some(&one_native_two_atspi_pids)),
            None
        );

        let earlier_title_does_not_mask_app_ambiguity = GenericToplevelSnapshot {
            toplevels: vec![
                toplevel(0xFF00_0000, "chromium", "Page A - Chromium"),
                toplevel(0xFF00_0001, "chromium", "Page B - Chromium"),
            ],
            atspi_windows: vec![
                atspi(Some(707), "chromium", "Page A - Chromium"),
                atspi(Some(808), "chromium", "Page C - Chromium"),
            ],
        };
        assert_eq!(
            check(
                707,
                0xFF00_0000,
                Some(&earlier_title_does_not_mask_app_ambiguity)
            ),
            None
        );

        let no_atspi_match = GenericToplevelSnapshot {
            toplevels: vec![toplevel(0xFF00_0000, "chromium", "Docs - Chromium")],
            atspi_windows: Vec::new(),
        };
        assert_eq!(check(707, 0xFF00_0000, Some(&no_atspi_match)), None);

        let empty_metadata = GenericToplevelSnapshot {
            toplevels: vec![toplevel(0xFF00_0000, "", "")],
            atspi_windows: vec![atspi(Some(707), "", "")],
        };
        assert_eq!(check(707, 0xFF00_0000, Some(&empty_metadata)), None);

        let unowned_atspi_title_match = GenericToplevelSnapshot {
            toplevels: vec![toplevel(0xFF00_0000, "chromium", "Docs - Chromium")],
            atspi_windows: vec![atspi(None, "chromium", "Docs - Chromium")],
        };
        assert_eq!(
            check(707, 0xFF00_0000, Some(&unowned_atspi_title_match)),
            None
        );

        let zero_pid_atspi_match = GenericToplevelSnapshot {
            toplevels: vec![toplevel(0xFF00_0000, "chromium", "Docs - Chromium")],
            atspi_windows: vec![atspi(Some(0), "chromium", "Docs - Chromium")],
        };
        assert_eq!(check(707, 0xFF00_0000, Some(&zero_pid_atspi_match)), None);
    }

    #[test]
    fn exact_title_pairing_wins_over_app_id_regardless_of_order() {
        let snap = GenericToplevelSnapshot {
            toplevels: vec![
                toplevel(0xFF00_0000, "DemoApp", "Unrelated"),
                toplevel(0xFF00_0001, "OtherApp", "Exact Match"),
            ],
            atspi_windows: vec![atspi(Some(707), "DemoApp", "Exact Match")],
        };
        // `0xFF00_0001` owns the unique title match; `0xFF00_0000` must not
        // steal it by `app_id`, and `0xFF00_0000`'s `app_id` matches the
        // paired AT-SPI `app_name`, so ownership stays indeterminate.
        assert_eq!(check(707, 0xFF00_0000, Some(&snap)), None);
        assert_eq!(check(707, 0xFF00_0001, Some(&snap)), None);
    }

    #[test]
    fn provider_selection_matches_dispatch_and_fails_closed() {
        let ext_win = toplevel((1u64 << 48) | 0xF000_0000, "chromium", "Ext");
        let wlr_win = toplevel(0xFF00_0000, "chromium", "Wlr");

        let wlr_called = Cell::new(false);
        let ext_plain_called = Cell::new(false);
        assert_eq!(
            select_generic_toplevels(
                || ToplevelProbe::Listing(raw(vec![ext_win.clone()], true)),
                || {
                    wlr_called.set(true);
                    ToplevelProbe::Unsupported
                },
                || {
                    ext_plain_called.set(true);
                    ToplevelProbe::Unsupported
                },
            ),
            Some(vec![ext_win.clone()])
        );
        assert!(!wlr_called.get());
        assert!(!ext_plain_called.get());

        assert_eq!(
            select_generic_toplevels(
                || ToplevelProbe::Listing(raw(vec![ext_win.clone()], false)),
                || ToplevelProbe::Listing(raw(vec![wlr_win.clone()], true)),
                || ToplevelProbe::Listing(raw(vec![ext_win.clone()], true)),
            ),
            None
        );

        assert_eq!(
            select_generic_toplevels(
                || ToplevelProbe::NotApplicable,
                || ToplevelProbe::Listing(raw(vec![wlr_win.clone()], true)),
                || ToplevelProbe::Unsupported,
            ),
            Some(vec![wlr_win.clone()])
        );

        assert_eq!(
            select_generic_toplevels(
                || ToplevelProbe::Listing(raw(Vec::new(), true)),
                || ToplevelProbe::Listing(raw(vec![wlr_win.clone()], true)),
                || ToplevelProbe::Unsupported,
            ),
            Some(vec![wlr_win])
        );

        let reprobed = Cell::new(false);
        assert_eq!(
            select_generic_toplevels(
                || ToplevelProbe::Listing(raw(Vec::new(), true)),
                || ToplevelProbe::Unsupported,
                || {
                    reprobed.set(true);
                    ToplevelProbe::Failed
                },
            ),
            Some(Vec::new())
        );
        assert!(!reprobed.get());

        assert_eq!(
            select_generic_toplevels(
                || ToplevelProbe::Unsupported,
                || ToplevelProbe::Listing(raw(Vec::new(), true)),
                || ToplevelProbe::Unsupported,
            ),
            Some(Vec::new())
        );

        assert_eq!(
            select_generic_toplevels(
                || ToplevelProbe::Unsupported,
                || ToplevelProbe::Listing(raw(Vec::new(), true)),
                || ToplevelProbe::Failed,
            ),
            None
        );

        assert_eq!(
            select_generic_toplevels(
                || ToplevelProbe::Unsupported,
                || ToplevelProbe::Unsupported,
                || ToplevelProbe::Listing(raw(vec![ext_win.clone()], true)),
            ),
            Some(vec![ext_win])
        );

        // Neither foreign-toplevel protocol supported -> never trust AT-SPI only.
        assert_eq!(
            select_generic_toplevels(
                || ToplevelProbe::Unsupported,
                || ToplevelProbe::Unsupported,
                || ToplevelProbe::Unsupported,
            ),
            None
        );

        assert_eq!(
            select_generic_toplevels(
                || ToplevelProbe::Failed,
                || ToplevelProbe::Unsupported,
                || ToplevelProbe::Unsupported,
            ),
            None
        );
        assert_eq!(
            select_generic_toplevels(
                || ToplevelProbe::NotApplicable,
                || ToplevelProbe::Failed,
                || ToplevelProbe::Unsupported,
            ),
            None
        );
    }
}

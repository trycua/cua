// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure selection, PID-ownership verification, activation confirmation, and
//! focus-restore decisions for generic wlroots Wayland compositors exposing
//! `zwlr_foreign_toplevel_manager_v1` without a dedicated compositor IPC
//! adapter (for example `labwc`).
//!
//! Kept outside `#[cfg(target_os = "linux")]` so its unit tests compile and
//! run on every host.

/// Presence of dedicated compositor adapters in the current session.
/// Generic `zwlr_foreign_toplevel_manager_v1` foreground activation is only
/// permitted on native Wayland when none of these adapters owns the session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DedicatedAdapters {
    pub wayland: bool,
    pub niri: bool,
    pub sway: bool,
    pub umbriel: bool,
    pub hyprland: bool,
    pub kwin: bool,
    pub gnome_shell: bool,
    pub injected: bool,
}

/// Whether generic wlroots `zwlr_foreign_toplevel_manager_v1` foreground
/// transactions may run for this session.
pub(crate) fn allow_generic_wlroots(adapters: DedicatedAdapters) -> bool {
    adapters.wayland
        && !(adapters.niri
            || adapters.sway
            || adapters.umbriel
            || adapters.hyprland
            || adapters.kwin
            || adapters.gnome_shell
            || adapters.injected)
}

/// Result of checking whether `window_id` is currently owned by a live `pid`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PidOwnership {
    /// `list_windows` (or a live enrichment pass) recorded `(pid, window_id)`
    /// for the currently running process instance of `pid`.
    Verified,
    /// `window_id` is owned by a different live process, or `pid` exited / was
    /// recycled since `(pid, window_id)` was recorded.
    Mismatch { owner_pid: Option<u32> },
    /// No live or stale ownership record exists yet for `window_id`.
    Unknown,
}

/// Classify whether `window_id` is currently owned by live `pid` from
/// `(recorded_pid, recorded_window_id, recorded_instance_id)` entries.
pub(crate) fn classify_pid_ownership(
    pid: u32,
    window_id: u64,
    entries: &[(u32, u64, u64)],
    mut instance_of: impl FnMut(u32) -> Option<u64>,
) -> PidOwnership {
    if pid == 0 {
        return PidOwnership::Unknown;
    }
    let current_instance = instance_of(pid);
    let mut saw_stale_exact = false;
    let mut other_owners = Vec::new();
    for &(entry_pid, entry_window, entry_instance) in entries {
        if entry_window != window_id {
            continue;
        }
        if entry_pid == pid {
            if current_instance == Some(entry_instance) {
                return PidOwnership::Verified;
            }
            saw_stale_exact = true;
        } else {
            other_owners.push((entry_pid, entry_instance));
        }
    }
    other_owners.sort_unstable();
    for (other_pid, entry_instance) in other_owners {
        if instance_of(other_pid) == Some(entry_instance) {
            return PidOwnership::Mismatch {
                owner_pid: Some(other_pid),
            };
        }
    }
    if saw_stale_exact || current_instance.is_none() {
        return PidOwnership::Mismatch { owner_pid: None };
    }
    PidOwnership::Unknown
}

/// Require a verified, live `(pid, window_id)` binding before activating or
/// delivering input on a generic wlroots session.
pub(crate) fn verify_pid_ownership(
    pid: u32,
    window_id: u64,
    ownership: PidOwnership,
) -> anyhow::Result<()> {
    if pid == 0 {
        anyhow::bail!(
            "foreground_unavailable: a target pid is required to confirm Wayland window \
             {window_id}; no input was sent"
        );
    }
    match ownership {
        PidOwnership::Verified => Ok(()),
        PidOwnership::Mismatch {
            owner_pid: Some(owner),
        } => anyhow::bail!(
            "foreground_unavailable: Wayland window {window_id} belongs to pid {owner}, not pid \
             {pid}; no input was sent"
        ),
        PidOwnership::Mismatch { owner_pid: None } => anyhow::bail!(
            "foreground_unavailable: Wayland window {window_id} is not owned by live pid {pid}; \
             no input was sent"
        ),
        PidOwnership::Unknown => anyhow::bail!(
            "foreground_unavailable: cannot verify that Wayland window {window_id} belongs to pid \
             {pid}; no input was sent"
        ),
    }
}

/// Whether a live toplevel's `(live_title, live_app_id)` conflicts with a
/// previously cached identity for the same `window_id` (for instance, after
/// the original window closed and another app received its connection-local
/// protocol id).
pub(crate) fn identity_conflicts(
    prior_title: &str,
    prior_app_id: &str,
    live_title: &str,
    live_app_id: &str,
) -> bool {
    if !prior_app_id.is_empty() {
        return prior_app_id != live_app_id;
    }
    !prior_title.is_empty() && prior_title != live_title
}

/// Snapshot of one `zwlr_foreign_toplevel_handle_v1` on a single connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LiveToplevel {
    pub protocol_id: u32,
    pub title: String,
    pub app_id: String,
    pub activated: bool,
    pub closed: bool,
}

/// Previously observed identity for `window_id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TargetIdentity {
    pub title: String,
    pub app_id: String,
    /// `true` when `app_id` came directly from a Wayland foreign-toplevel
    /// protocol; `false` when it came from an AT-SPI `app_name`, which may
    /// differ in casing or formatting from the Wayland `app_id`.
    pub app_id_exact: bool,
}

/// Why a target `window_id` could not be resolved to one unique live toplevel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResolveError {
    NotFound,
    Ambiguous { count: usize },
}

fn sole_id(mut iter: impl Iterator<Item = u32>) -> Option<Result<u32, ResolveError>> {
    let first = iter.next()?;
    let extra = iter.count();
    if extra == 0 {
        Some(Ok(first))
    } else {
        Some(Err(ResolveError::Ambiguous { count: 1 + extra }))
    }
}

/// Resolve `window_id` to a single non-closed `protocol_id` in `toplevels`.
///
/// Ambiguous matches are refused instead of picking an arbitrary window, and a
/// known identity that no longer matches any live toplevel never falls back to
/// a raw connection-local `protocol_id` that may have been reassigned.
pub(crate) fn resolve_target(
    window_id: u64,
    identity: Option<&TargetIdentity>,
    toplevels: &[LiveToplevel],
) -> Result<u32, ResolveError> {
    let live = || toplevels.iter().filter(|tl| !tl.closed);
    if let Some(identity) = identity {
        let has_title = !identity.title.is_empty();
        let has_app_id = !identity.app_id.is_empty();
        if has_title && has_app_id {
            if let Some(found) = sole_id(
                live()
                    .filter(|tl| tl.title == identity.title && tl.app_id == identity.app_id)
                    .map(|tl| tl.protocol_id),
            ) {
                return found;
            }
            if identity.app_id_exact {
                // Keep exact compositor app_id binding so a different app
                // cannot hijack input by matching the window title. When only
                // the title changed (e.g. tab navigation), a unique app_id
                // match still identifies the window.
                return sole_id(
                    live()
                        .filter(|tl| tl.app_id == identity.app_id)
                        .map(|tl| tl.protocol_id),
                )
                .unwrap_or(Err(ResolveError::NotFound));
            }
        }
        if has_title {
            if let Some(found) = sole_id(
                live()
                    .filter(|tl| tl.title == identity.title)
                    .map(|tl| tl.protocol_id),
            ) {
                return found;
            }
        }
        if has_app_id {
            if let Some(found) = sole_id(
                live()
                    .filter(|tl| tl.app_id == identity.app_id)
                    .map(|tl| tl.protocol_id),
            ) {
                return found;
            }
        }
        if has_title || has_app_id {
            return Err(ResolveError::NotFound);
        }
    }
    let Ok(protocol_id) = u32::try_from(window_id) else {
        return Err(ResolveError::NotFound);
    };
    live()
        .find(|tl| tl.protocol_id == protocol_id)
        .map(|tl| tl.protocol_id)
        .ok_or(ResolveError::NotFound)
}

/// Format a [`ResolveError`] as a `foreground_unavailable` refusal message.
pub(crate) fn format_resolve_error(pid: u32, window_id: u64, error: ResolveError) -> String {
    match error {
        ResolveError::NotFound => format!(
            "foreground_unavailable: Wayland window {window_id} for pid {pid} is no longer \
             present or could not be matched; call list_windows again; no input was sent"
        ),
        ResolveError::Ambiguous { count } => format!(
            "foreground_unavailable: ambiguous Wayland toplevel match for window {window_id} \
             (pid {pid}): {count} live windows match; call list_windows again; no input was sent"
        ),
    }
}

/// Decision produced by inspecting live toplevels at the start of a foreground
/// transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SavePlan {
    /// The target toplevel is already live and activated; run the body without
    /// requesting activation or restoring focus afterwards.
    AlreadyFocused,
    /// The target must be activated. `prior` holds the sole previously
    /// activated non-closed toplevel when one exists.
    NeedsActivation { prior: Option<u32> },
}

/// Inspect `toplevels` to decide whether `target_id` needs activation and, if
/// so, which prior toplevel to restore after the transaction body runs.
pub(crate) fn plan_save(
    target_id: u32,
    toplevels: &[LiveToplevel],
) -> Result<SavePlan, ResolveError> {
    let target = toplevels
        .iter()
        .find(|tl| !tl.closed && tl.protocol_id == target_id)
        .ok_or(ResolveError::NotFound)?;
    if target.activated {
        return Ok(SavePlan::AlreadyFocused);
    }
    let mut active_others = toplevels
        .iter()
        .filter(|tl| !tl.closed && tl.activated && tl.protocol_id != target_id)
        .map(|tl| tl.protocol_id);
    let prior = match (active_others.next(), active_others.next()) {
        (Some(id), None) => Some(id),
        // With zero or multiple activated peers, do not guess which to restore.
        _ => None,
    };
    Ok(SavePlan::NeedsActivation { prior })
}

/// Observed activation readiness for a single toplevel handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActivationState {
    Confirmed,
    Pending,
    Closed,
}

/// Check whether `target_id` is currently live and activated.
pub(crate) fn check_activation(target_id: u32, toplevels: &[LiveToplevel]) -> ActivationState {
    match toplevels.iter().find(|tl| tl.protocol_id == target_id) {
        None => ActivationState::Closed,
        Some(tl) if tl.closed => ActivationState::Closed,
        Some(tl) if tl.activated => ActivationState::Confirmed,
        Some(_) => ActivationState::Pending,
    }
}

/// Decision produced when restoring focus after a foreground transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RestorePlan {
    /// Leave focus where it is (no prior window, prior closed, prior already
    /// activated, or focus moved to a third window).
    Skip,
    /// Re-activate `protocol_id` and wait for confirmation.
    Activate(u32),
}

/// Decide whether to restore `prior` after acting on `target_id`.
pub(crate) fn plan_restore(
    target_id: u32,
    prior: Option<u32>,
    toplevels: &[LiveToplevel],
) -> RestorePlan {
    let Some(prior_id) = prior else {
        return RestorePlan::Skip;
    };
    if prior_id == target_id {
        return RestorePlan::Skip;
    }
    let Some(prior_tl) = toplevels
        .iter()
        .find(|tl| !tl.closed && tl.protocol_id == prior_id)
    else {
        return RestorePlan::Skip;
    };
    if prior_tl.activated {
        return RestorePlan::Skip;
    }
    let moved_to_third = toplevels.iter().any(|tl| {
        !tl.closed && tl.activated && tl.protocol_id != target_id && tl.protocol_id != prior_id
    });
    if moved_to_third {
        return RestorePlan::Skip;
    }
    RestorePlan::Activate(prior_id)
}

/// Deterministic summary of currently activated, non-closed toplevels for
/// refusal diagnostics.
pub(crate) fn active_summary(toplevels: &[LiveToplevel]) -> String {
    let mut active: Vec<String> = toplevels
        .iter()
        .filter(|tl| !tl.closed && tl.activated)
        .map(|tl| match (tl.title.is_empty(), tl.app_id.is_empty()) {
            (true, true) => tl.protocol_id.to_string(),
            (false, true) => format!("{} ({})", tl.protocol_id, tl.title),
            (true, false) => format!("{} [{}]", tl.protocol_id, tl.app_id),
            (false, false) => format!("{} ({} [{}])", tl.protocol_id, tl.title, tl.app_id),
        })
        .collect();
    active.sort();
    if active.is_empty() {
        "none".to_owned()
    } else {
        active.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tl(id: u32, title: &str, app_id: &str, activated: bool) -> LiveToplevel {
        LiveToplevel {
            protocol_id: id,
            title: title.to_owned(),
            app_id: app_id.to_owned(),
            activated,
            closed: false,
        }
    }

    fn exact_id(title: &str, app_id: &str) -> TargetIdentity {
        TargetIdentity {
            title: title.to_owned(),
            app_id: app_id.to_owned(),
            app_id_exact: true,
        }
    }

    fn atspi_id(title: &str, app_name: &str) -> TargetIdentity {
        TargetIdentity {
            title: title.to_owned(),
            app_id: app_name.to_owned(),
            app_id_exact: false,
        }
    }

    fn generic_wayland() -> DedicatedAdapters {
        DedicatedAdapters {
            wayland: true,
            ..DedicatedAdapters::default()
        }
    }

    #[test]
    fn allow_generic_wlroots_requires_wayland_and_no_dedicated_adapter() {
        assert!(allow_generic_wlroots(generic_wayland()));
        assert!(!allow_generic_wlroots(DedicatedAdapters::default()));

        let blocked = [
            DedicatedAdapters {
                niri: true,
                ..generic_wayland()
            },
            DedicatedAdapters {
                sway: true,
                ..generic_wayland()
            },
            DedicatedAdapters {
                umbriel: true,
                ..generic_wayland()
            },
            DedicatedAdapters {
                hyprland: true,
                ..generic_wayland()
            },
            DedicatedAdapters {
                kwin: true,
                ..generic_wayland()
            },
            DedicatedAdapters {
                gnome_shell: true,
                ..generic_wayland()
            },
            DedicatedAdapters {
                injected: true,
                ..generic_wayland()
            },
        ];
        for adapters in blocked {
            assert!(!allow_generic_wlroots(adapters), "{adapters:?}");
        }
    }

    #[test]
    fn classify_and_verify_pid_ownership_accepts_verified_and_refuses_mismatch_or_unknown() {
        let win = 0xff00_0000_u64;
        let entries = [(707, win, 1001), (800, win + 1, 2002), (900, win + 2, 3003)];
        let instances = |pid: u32| match pid {
            707 => Some(1001),
            800 => Some(2002),
            900 => Some(9999), // recycled PID
            _ => None,
        };

        assert_eq!(
            classify_pid_ownership(707, win, &entries, instances),
            PidOwnership::Verified
        );
        verify_pid_ownership(707, win, PidOwnership::Verified).unwrap();

        // Wrong PID for a window owned by another live process.
        let wrong = classify_pid_ownership(800, win, &entries, instances);
        assert_eq!(
            wrong,
            PidOwnership::Mismatch {
                owner_pid: Some(707)
            }
        );
        let err = verify_pid_ownership(800, win, wrong)
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("foreground_unavailable:"));
        assert!(err.contains("707") && err.contains("800"));

        // Recycled PID on exact entry is rejected as stale.
        let stale = classify_pid_ownership(900, win + 2, &entries, instances);
        assert_eq!(stale, PidOwnership::Mismatch { owner_pid: None });
        assert!(verify_pid_ownership(900, win + 2, stale)
            .unwrap_err()
            .to_string()
            .starts_with("foreground_unavailable:"));

        // Dead PID is rejected even when no record exists for the window.
        let dead = classify_pid_ownership(404, win + 9, &entries, instances);
        assert_eq!(dead, PidOwnership::Mismatch { owner_pid: None });

        // Live PID with no record yields Unknown, which verify refuses.
        let unknown = classify_pid_ownership(707, win + 9, &entries, instances);
        assert_eq!(unknown, PidOwnership::Unknown);
        assert!(verify_pid_ownership(707, win + 9, unknown)
            .unwrap_err()
            .to_string()
            .starts_with("foreground_unavailable:"));

        // Zero PID is always rejected even if ownership were Verified.
        assert_eq!(
            classify_pid_ownership(0, win, &entries, instances),
            PidOwnership::Unknown
        );
        assert!(verify_pid_ownership(0, win, PidOwnership::Verified)
            .unwrap_err()
            .to_string()
            .starts_with("foreground_unavailable:"));

        // A dead prior owner does not mask a live verified entry for the new owner.
        let replaced = [(555, win, 55), (707, win, 1001)];
        assert_eq!(
            classify_pid_ownership(707, win, &replaced, instances),
            PidOwnership::Verified
        );
        // A dead prior owner does not block refresh (Unknown) for an unrecorded live pid.
        let dead_only = [(555, win, 55)];
        assert_eq!(
            classify_pid_ownership(707, win, &dead_only, instances),
            PidOwnership::Unknown
        );
    }

    #[test]
    fn identity_conflicts_detects_app_or_bare_title_replacement() {
        assert!(!identity_conflicts(
            "Tab 1", "chromium", "Tab 2", "chromium"
        ));
        assert!(identity_conflicts("Tab 1", "chromium", "Tab 1", "foot"));
        assert!(identity_conflicts("Tab 1", "", "bash", "foot"));
        assert!(!identity_conflicts("Tab 1", "", "Tab 1", "foot"));
        assert!(!identity_conflicts("", "", "bash", "foot"));
    }

    #[test]
    fn resolve_target_matches_uniquely_and_rejects_ambiguous_or_spoofed_toplevels() {
        let a = 0xff00_0000_u32;
        let b = 0xff00_0001_u32;

        // Two apps sharing the same title are disambiguated by exact (title, app_id).
        let shared_title = [
            tl(a, "Settings", "chromium", false),
            tl(b, "Settings", "org.gnome.Settings", true),
        ];
        assert_eq!(
            resolve_target(
                u64::from(a),
                Some(&exact_id("Settings", "chromium")),
                &shared_title
            ),
            Ok(a)
        );
        assert_eq!(
            resolve_target(
                u64::from(b),
                Some(&exact_id("Settings", "org.gnome.Settings")),
                &shared_title
            ),
            Ok(b)
        );

        // Two windows with identical (title, app_id) refuse as ambiguous.
        let dup = [
            tl(a, "New Tab", "chromium", false),
            tl(b, "New Tab", "chromium", true),
        ];
        assert_eq!(
            resolve_target(u64::from(a), Some(&exact_id("New Tab", "chromium")), &dup),
            Err(ResolveError::Ambiguous { count: 2 })
        );

        // After navigation changes the title, a unique app_id still resolves.
        let navigated = [
            tl(a, "Example Domain", "chromium", false),
            tl(b, "shell", "foot", true),
        ];
        assert_eq!(
            resolve_target(
                u64::from(a),
                Some(&exact_id("New Tab", "chromium")),
                &navigated
            ),
            Ok(a)
        );

        // After navigation with two Chromium windows open, refuse as ambiguous.
        let navigated_two = [
            tl(a, "Example Domain", "chromium", false),
            tl(b, "Settings", "chromium", true),
        ];
        assert_eq!(
            resolve_target(
                u64::from(a),
                Some(&exact_id("New Tab", "chromium")),
                &navigated_two
            ),
            Err(ResolveError::Ambiguous { count: 2 })
        );

        // Exact app_id prevents another app from hijacking by matching the old title.
        let spoofed = [tl(a, "New Tab", "foot", true)];
        assert_eq!(
            resolve_target(
                u64::from(a),
                Some(&exact_id("New Tab", "chromium")),
                &spoofed
            ),
            Err(ResolveError::NotFound)
        );

        // A closed cached identity never falls back to a reused raw protocol id.
        let reused = [tl(a, "bash", "foot", true)];
        assert_eq!(
            resolve_target(
                u64::from(a),
                Some(&exact_id("New Tab", "chromium")),
                &reused
            ),
            Err(ResolveError::NotFound)
        );

        // Closed duplicates are ignored so the single live window still resolves.
        let mut with_closed = [
            tl(a, "New Tab", "chromium", false),
            tl(b, "New Tab", "chromium", false),
        ];
        with_closed[0].closed = true;
        assert_eq!(
            resolve_target(
                u64::from(b),
                Some(&exact_id("New Tab", "chromium")),
                &with_closed
            ),
            Ok(b)
        );

        // AT-SPI identity (app_id_exact = false) resolves unique title despite app_name mismatch.
        let atspi_case = [tl(a, "Example Domain", "chromium", false)];
        assert_eq!(
            resolve_target(
                0x0007_0001_0000,
                Some(&atspi_id("Example Domain", "Chromium")),
                &atspi_case
            ),
            Ok(a)
        );
        // AT-SPI identity refuses when two live windows share the title.
        assert_eq!(
            resolve_target(
                0x0007_0001_0000,
                Some(&atspi_id("Settings", "Chromium")),
                &shared_title
            ),
            Err(ResolveError::Ambiguous { count: 2 })
        );

        // Empty or missing identity falls back to u32 protocol id only when live.
        let live_only = [tl(a, "", "", false)];
        assert_eq!(resolve_target(u64::from(a), None, &live_only), Ok(a));
        assert_eq!(
            resolve_target(u64::from(a), Some(&exact_id("", "")), &live_only),
            Ok(a)
        );
        assert_eq!(
            resolve_target(u64::from(u32::MAX) + 1, None, &live_only),
            Err(ResolveError::NotFound)
        );
        let mut closed_only = live_only;
        closed_only[0].closed = true;
        assert_eq!(
            resolve_target(u64::from(a), None, &closed_only),
            Err(ResolveError::NotFound)
        );
    }

    #[test]
    fn plan_save_handles_already_focused_sole_prior_none_multiple_and_closed() {
        let a = 0xff00_0000_u32;
        let b = 0xff00_0001_u32;
        let c = 0xff00_0002_u32;

        assert_eq!(
            plan_save(
                a,
                &[
                    tl(a, "Browser", "chromium", true),
                    tl(b, "Term", "foot", false)
                ]
            ),
            Ok(SavePlan::AlreadyFocused)
        );
        assert_eq!(
            plan_save(
                a,
                &[
                    tl(a, "Browser", "chromium", false),
                    tl(b, "Term", "foot", true)
                ]
            ),
            Ok(SavePlan::NeedsActivation { prior: Some(b) })
        );
        assert_eq!(
            plan_save(
                a,
                &[
                    tl(a, "Browser", "chromium", false),
                    tl(b, "Term", "foot", false)
                ]
            ),
            Ok(SavePlan::NeedsActivation { prior: None })
        );
        // Multiple active peers: do not guess which to restore.
        assert_eq!(
            plan_save(
                a,
                &[
                    tl(a, "Browser", "chromium", false),
                    tl(b, "Term", "foot", true),
                    tl(c, "Editor", "code", true),
                ]
            ),
            Ok(SavePlan::NeedsActivation { prior: None })
        );
        // Closed target is rejected.
        let mut closed_target = [tl(a, "Browser", "chromium", true)];
        closed_target[0].closed = true;
        assert_eq!(plan_save(a, &closed_target), Err(ResolveError::NotFound));
    }

    #[test]
    fn check_activation_and_plan_restore_preserve_safety_and_newer_focus() {
        let a = 0xff00_0000_u32;
        let b = 0xff00_0001_u32;
        let c = 0xff00_0002_u32;

        assert_eq!(
            check_activation(a, &[tl(a, "A", "a", true)]),
            ActivationState::Confirmed
        );
        assert_eq!(
            check_activation(a, &[tl(a, "A", "a", false), tl(b, "B", "b", true)]),
            ActivationState::Pending
        );
        assert_eq!(check_activation(a, &[]), ActivationState::Closed);
        let mut closed_active = tl(a, "A", "a", true);
        closed_active.closed = true;
        assert_eq!(
            check_activation(a, &[closed_active]),
            ActivationState::Closed
        );

        // Restore when target holds focus and prior is open and inactive.
        assert_eq!(
            plan_restore(a, Some(b), &[tl(a, "A", "a", true), tl(b, "B", "b", false)]),
            RestorePlan::Activate(b)
        );
        // Skip when prior is None, equals target, closed, missing, or already active.
        assert_eq!(
            plan_restore(a, None, &[tl(a, "A", "a", true)]),
            RestorePlan::Skip
        );
        assert_eq!(
            plan_restore(a, Some(a), &[tl(a, "A", "a", false)]),
            RestorePlan::Skip
        );
        assert_eq!(
            plan_restore(a, Some(b), &[tl(a, "A", "a", true)]),
            RestorePlan::Skip
        );
        let mut closed_prior = tl(b, "B", "b", false);
        closed_prior.closed = true;
        assert_eq!(
            plan_restore(a, Some(b), &[tl(a, "A", "a", true), closed_prior]),
            RestorePlan::Skip
        );
        assert_eq!(
            plan_restore(a, Some(b), &[tl(a, "A", "a", false), tl(b, "B", "b", true)]),
            RestorePlan::Skip
        );
        // Skip when focus moved to a third window (newer user choice / dialog).
        assert_eq!(
            plan_restore(
                a,
                Some(b),
                &[
                    tl(a, "A", "a", false),
                    tl(b, "B", "b", false),
                    tl(c, "Dialog", "chromium", true),
                ]
            ),
            RestorePlan::Skip
        );
    }

    #[test]
    fn active_summary_and_resolve_error_formatting_are_deterministic() {
        let mut closed = tl(4, "Gone", "gone", true);
        closed.closed = true;
        assert_eq!(active_summary(&[closed.clone()]), "none");
        let list = [
            tl(3, "", "foot", true),
            tl(1, "New Tab", "chromium", true),
            tl(2, "Untitled", "", true),
            tl(5, "", "", true),
            closed,
        ];
        assert_eq!(
            active_summary(&list),
            "1 (New Tab [chromium]), 2 (Untitled), 3 [foot], 5"
        );

        let not_found = format_resolve_error(707, 4_278_190_080, ResolveError::NotFound);
        assert!(not_found.starts_with("foreground_unavailable:"));
        assert!(not_found.contains("707") && not_found.contains("4278190080"));
        assert!(not_found.contains("no input was sent"));

        let amb = format_resolve_error(707, 4_278_190_080, ResolveError::Ambiguous { count: 3 });
        assert!(amb.starts_with("foreground_unavailable:"));
        assert!(amb.contains("3 live windows"));
        assert!(amb.contains("no input was sent"));
    }

    struct SimulatedScenario<'a> {
        adapters: DedicatedAdapters,
        pid: u32,
        window_id: u64,
        ownership: PidOwnership,
        identity: Option<&'a TargetIdentity>,
        initial: &'a [LiveToplevel],
        after_activate: &'a [LiveToplevel],
        after_body: &'a [LiveToplevel],
    }

    /// Simulates the shared `interaction::transaction` lifecycle over
    /// `wlr_foreign_toplevel` decisions so both `type_text` and `press_key`
    /// dispatch flows are exercised across every host (including off-Linux).
    fn run_simulated_foreground<T>(
        scenario: SimulatedScenario<'_>,
        body: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<(T, Vec<u32>)> {
        let SimulatedScenario {
            adapters,
            pid,
            window_id,
            ownership,
            identity,
            initial,
            after_activate,
            after_body,
        } = scenario;
        anyhow::ensure!(
            allow_generic_wlroots(adapters),
            "foreground_unavailable: no trusted Wayland compositor adapter can confirm exact \
             target window {window_id} for pid {pid}; no global keyboard input was sent"
        );
        verify_pid_ownership(pid, window_id, ownership)?;
        let target_id = resolve_target(window_id, identity, initial)
            .map_err(|err| anyhow::Error::msg(format_resolve_error(pid, window_id, err)))?;
        let mut activated_ids = Vec::new();
        let save = plan_save(target_id, initial)
            .map_err(|err| anyhow::Error::msg(format_resolve_error(pid, window_id, err)))?;
        let SavePlan::NeedsActivation { prior } = save else {
            return Ok((body()?, activated_ids));
        };
        activated_ids.push(target_id);
        let result = match check_activation(target_id, after_activate) {
            ActivationState::Confirmed => body(),
            ActivationState::Closed => Err(anyhow::anyhow!(
                "foreground_unavailable: Wayland window {window_id} for pid {pid} closed before \
                 activation was confirmed; no input was sent"
            )),
            ActivationState::Pending => Err(anyhow::anyhow!(
                "foreground_unavailable: Wayland compositor did not confirm activation of Wayland \
                 window {window_id} for pid {pid} (active: {}); no input was sent",
                active_summary(after_activate)
            )),
        };
        if let RestorePlan::Activate(prior_id) = plan_restore(target_id, prior, after_body) {
            activated_ids.push(prior_id);
        }
        Ok((result?, activated_ids))
    }

    #[test]
    fn type_text_and_press_key_generic_wlroots_activate_dispatch_and_restore() {
        let browser = 0xff00_0000_u32;
        let term = 0xff00_0001_u32;
        let id = exact_id("New Tab - Chromium", "chromium");
        let initial = [
            tl(browser, "New Tab - Chromium", "chromium", false),
            tl(term, "foot", "foot", true),
        ];
        let focused_browser = [
            tl(browser, "New Tab - Chromium", "chromium", true),
            tl(term, "foot", "foot", false),
        ];

        // type_text activates browser, types once, and restores terminal.
        let mut typed = Vec::new();
        let (_, seq) = run_simulated_foreground(
            SimulatedScenario {
                adapters: generic_wayland(),
                pid: 707,
                window_id: u64::from(browser),
                ownership: PidOwnership::Verified,
                identity: Some(&id),
                initial: &initial,
                after_activate: &focused_browser,
                after_body: &focused_browser,
            },
            || {
                typed.push("https://example.com");
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(typed, vec!["https://example.com"]);
        assert_eq!(seq, vec![browser, term]);

        // press_key when already focused skips activation and restore.
        let mut pressed = Vec::new();
        let (_, seq) = run_simulated_foreground(
            SimulatedScenario {
                adapters: generic_wayland(),
                pid: 707,
                window_id: u64::from(browser),
                ownership: PidOwnership::Verified,
                identity: Some(&id),
                initial: &focused_browser,
                after_activate: &focused_browser,
                after_body: &focused_browser,
            },
            || {
                pressed.push("Return");
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(pressed, vec!["Return"]);
        assert!(seq.is_empty());

        // press_key when nothing was active activates browser and skips restore.
        let unfocused = [tl(browser, "New Tab - Chromium", "chromium", false)];
        let mut pressed_unfocused = false;
        let (_, seq) = run_simulated_foreground(
            SimulatedScenario {
                adapters: generic_wayland(),
                pid: 707,
                window_id: u64::from(browser),
                ownership: PidOwnership::Verified,
                identity: Some(&id),
                initial: &unfocused,
                after_activate: &focused_browser,
                after_body: &focused_browser,
            },
            || {
                pressed_unfocused = true;
                Ok(())
            },
        )
        .unwrap();
        assert!(pressed_unfocused);
        assert_eq!(seq, vec![browser]);
    }

    #[test]
    fn type_text_and_press_key_refuse_without_sending_when_wrong_window_or_unconfirmed() {
        let browser = 0xff00_0000_u32;
        let term = 0xff00_0001_u32;
        let id = exact_id("New Tab - Chromium", "chromium");
        let initial = [
            tl(browser, "New Tab - Chromium", "chromium", false),
            tl(term, "foot", "foot", true),
        ];

        // Compositor ignored activate(browser); term stayed active -> must NOT type.
        let mut sent = false;
        let err = run_simulated_foreground(
            SimulatedScenario {
                adapters: generic_wayland(),
                pid: 707,
                window_id: u64::from(browser),
                ownership: PidOwnership::Verified,
                identity: Some(&id),
                initial: &initial,
                after_activate: &initial,
                after_body: &initial,
            },
            || {
                sent = true;
                Ok(())
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            !sent,
            "input must never be sent when wrong window remains active"
        );
        assert!(err.starts_with("foreground_unavailable:"));
        assert!(err.contains("foot [foot]"));

        // Target closed before activation confirmed -> must NOT press key.
        let mut closed_browser = tl(browser, "New Tab - Chromium", "chromium", false);
        closed_browser.closed = true;
        let after_close = [closed_browser, tl(term, "foot", "foot", true)];
        let err = run_simulated_foreground(
            SimulatedScenario {
                adapters: generic_wayland(),
                pid: 707,
                window_id: u64::from(browser),
                ownership: PidOwnership::Verified,
                identity: Some(&id),
                initial: &initial,
                after_activate: &after_close,
                after_body: &after_close,
            },
            || {
                sent = true;
                Ok(())
            },
        )
        .unwrap_err()
        .to_string();
        assert!(!sent);
        assert!(err.starts_with("foreground_unavailable:"));
        assert!(err.contains("closed"));

        // Wrong PID -> must NOT activate or type.
        let err = run_simulated_foreground(
            SimulatedScenario {
                adapters: generic_wayland(),
                pid: 800,
                window_id: u64::from(browser),
                ownership: PidOwnership::Mismatch {
                    owner_pid: Some(707),
                },
                identity: Some(&id),
                initial: &initial,
                after_activate: &initial,
                after_body: &initial,
            },
            || {
                sent = true;
                Ok(())
            },
        )
        .unwrap_err()
        .to_string();
        assert!(!sent);
        assert!(err.starts_with("foreground_unavailable:"));

        // Dedicated adapter active (e.g. Sway) -> must NOT fall back to generic wlr.
        let err = run_simulated_foreground(
            SimulatedScenario {
                adapters: DedicatedAdapters {
                    sway: true,
                    ..generic_wayland()
                },
                pid: 707,
                window_id: u64::from(browser),
                ownership: PidOwnership::Verified,
                identity: Some(&id),
                initial: &initial,
                after_activate: &initial,
                after_body: &initial,
            },
            || {
                sent = true;
                Ok(())
            },
        )
        .unwrap_err()
        .to_string();
        assert!(!sent);
        assert!(err.starts_with("foreground_unavailable:"));
    }
}

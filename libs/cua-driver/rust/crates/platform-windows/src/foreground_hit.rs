// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Point-ownership check for coordinate-routed Windows foreground clicks.
//!
//! `SendInput` mouse events go to whichever visible top-level window is on top
//! at the screen point, not to `GetForegroundWindow()`. A window can hold the
//! foreground while still sitting behind another window — for example the shell
//! desktop (`Progman` / `WorkerW`), which stays beneath ordinary windows, or an
//! ordinary window beneath an always-on-top window. Before moving the cursor or
//! sending mouse input, the foreground click path checks that the window at the
//! point belongs to the requested target (or an owned popup, an active menu, or
//! the desktop shell's companion `WorkerW` host) and refuses otherwise.

use cua_driver_core::os::{Refusal, RefusalCode};

/// Class name of standard Win32 pop-up and drop-down menu windows.
///
/// These windows have no `GW_OWNER`, so they are matched through the menu
/// thread's active `GUITHREADINFO.hwndMenuOwner`.
pub(crate) const WIN32_MENU_CLASS: &str = "#32768";

const DESKTOP_WORKER_CLASS: &str = "WorkerW";
const MAX_OWNER_CHAIN_DEPTH: usize = 64;

/// Whether `class_name` is Explorer's desktop worker window class.
pub(crate) fn is_desktop_worker_class(class_name: &str) -> bool {
    class_name == DESKTOP_WORKER_CLASS
}

/// Identity of the foreground window a click intends to reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClickTarget {
    /// Top-level root HWND of the requested target window.
    pub root: u64,
    /// Owning PID captured when the target was brought to the front.
    pub pid: u32,
    /// Whether `root` is the OS shell desktop window (`GetShellWindow()`).
    pub is_shell_window: bool,
}

/// Active Win32 menu owner reported by `GUITHREADINFO` for a `#32768` window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MenuOwner {
    /// Top-level root HWND of `hwndMenuOwner`.
    pub root: u64,
    /// Current owning PID of `root`.
    pub pid: u32,
    /// Whether `root` is a `WorkerW` window directly hosting `SHELLDLL_DefView`.
    pub is_desktop_worker_host: bool,
}

/// Top-level window observed at the click screen point via `WindowFromPoint`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PointHit<'a> {
    /// Top-level root HWND at the point, or `0` if no window lies there.
    pub root: u64,
    /// Current owning PID of `root`, if it is still a live window.
    pub pid: Option<u32>,
    /// Whether `root` is currently visible.
    pub visible: bool,
    /// Win32 class name of `root` (empty when not needed or unavailable).
    pub class_name: &'a str,
    /// Whether `root` directly hosts a `SHELLDLL_DefView` child.
    pub has_shell_defview: bool,
    /// Active menu owner when `root` is a `#32768` window whose thread is in
    /// menu mode.
    pub active_menu_owner: Option<MenuOwner>,
}

/// Decision for a single pre-click point-ownership probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClickHitDecision {
    /// The target window (or a valid owned, menu, or companion desktop surface)
    /// owns the point and may receive the synthesized click.
    Allow,
    /// The requested target window is no longer live or changed owning PID.
    TargetUnavailable,
    /// Another window (or no window, when `cover == 0`) owns the point.
    Occluded { cover: u64 },
}

type ProbeOutcome<E> = Result<ClickHitDecision, E>;

fn is_companion_desktop_host(
    target: ClickTarget,
    class_name: &str,
    has_shell_defview: bool,
) -> bool {
    target.is_shell_window && is_desktop_worker_class(class_name) && has_shell_defview
}

fn same_pid_owner_reaches(
    start: u64,
    target_root: u64,
    root_pid: u32,
    owner_of: &mut impl FnMut(u64) -> Option<(u64, u32)>,
) -> bool {
    if start == 0 || target_root == 0 || root_pid == 0 {
        return false;
    }
    let mut current = start;
    for _ in 0..MAX_OWNER_CHAIN_DEPTH {
        let Some((owner, owner_pid)) = owner_of(current) else {
            return false;
        };
        if owner == 0 || owner_pid != root_pid {
            return false;
        }
        if owner == target_root {
            return true;
        }
        if owner == current || owner == start {
            return false;
        }
        current = owner;
    }
    false
}

/// Decide whether a foreground `SendInput` click at the point described by
/// `hit` may proceed toward `target`.
///
/// Unlike post-click foreground validation, a dismissed target never allows
/// clicking through to its prior owner. Every hop along a `GW_OWNER` chain must
/// stay in `target_root_pid`, and unrelated same-PID siblings (such as a File
/// Explorer window or taskbar over the desktop) are rejected as occluded.
pub(crate) fn decide_click_hit(
    target: ClickTarget,
    target_live_pid: Option<u32>,
    target_root_pid: Option<u32>,
    hit: PointHit<'_>,
    mut owner_of: impl FnMut(u64) -> Option<(u64, u32)>,
) -> ClickHitDecision {
    if target.root == 0 || target.pid == 0 || target_live_pid != Some(target.pid) {
        return ClickHitDecision::TargetUnavailable;
    }
    let Some(root_pid) = target_root_pid.filter(|&pid| pid != 0) else {
        return ClickHitDecision::TargetUnavailable;
    };
    if hit.root == 0 {
        return ClickHitDecision::Occluded { cover: 0 };
    }
    if !hit.visible || hit.pid != Some(root_pid) {
        return ClickHitDecision::Occluded { cover: hit.root };
    }
    if hit.root == target.root {
        return ClickHitDecision::Allow;
    }
    if is_companion_desktop_host(target, hit.class_name, hit.has_shell_defview) {
        return ClickHitDecision::Allow;
    }
    if same_pid_owner_reaches(hit.root, target.root, root_pid, &mut owner_of) {
        return ClickHitDecision::Allow;
    }
    if hit.class_name == WIN32_MENU_CLASS {
        if let Some(menu_owner) = hit.active_menu_owner {
            if menu_owner.root != 0
                && menu_owner.pid == root_pid
                && (menu_owner.root == target.root
                    || (target.is_shell_window && menu_owner.is_desktop_worker_host)
                    || same_pid_owner_reaches(
                        menu_owner.root,
                        target.root,
                        root_pid,
                        &mut owner_of,
                    ))
            {
                return ClickHitDecision::Allow;
            }
        }
    }
    ClickHitDecision::Occluded { cover: hit.root }
}

/// Drive a bounded hit-test wait using a caller-supplied wait loop (in
/// production, `desktop().await_fact`).
///
/// Stops immediately on `Allow`, `TargetUnavailable`, or a dispatch error.
/// Retries only while the point is occluded and returns the most recently
/// observed covering handle if the wait expires.
pub(crate) fn wait_for_click_hit<E>(
    mut check_dispatch: impl FnMut() -> Result<(), E>,
    mut probe: impl FnMut() -> ClickHitDecision,
    wait: impl FnOnce(&mut dyn FnMut() -> Option<ProbeOutcome<E>>) -> Option<ProbeOutcome<E>>,
) -> ProbeOutcome<E> {
    let mut last_cover = 0u64;
    let mut step = || {
        if let Err(err) = check_dispatch() {
            return Some(Err(err));
        }
        match probe() {
            ClickHitDecision::Occluded { cover } => {
                last_cover = cover;
                None
            }
            terminal => Some(Ok(terminal)),
        }
    };
    match wait(&mut step) {
        Some(result) => result,
        None => {
            check_dispatch()?;
            Ok(ClickHitDecision::Occluded { cover: last_cover })
        }
    }
}

/// Build the fail-closed `target_occluded` refusal for a covered foreground
/// click. No escalation is attached because delivery is already foreground.
pub(crate) fn occluded_click_refusal(
    pid: u32,
    hwnd: u64,
    (x, y): (i32, i32),
    cover: u64,
    cover_label: Option<&str>,
) -> Refusal {
    let detail = if cover == 0 {
        format!("no window is at the click point ({x}, {y})")
    } else {
        match cover_label.map(str::trim).filter(|label| !label.is_empty()) {
            Some(label) => format!("{label} covers the click point ({x}, {y})"),
            None => format!("another window covers the click point ({x}, {y})"),
        }
    };
    Refusal::new(RefusalCode::TargetOccluded, detail).target(pid, hwnd)
}

/// Build the refusal for a point that the target window does not hold. Nothing
/// covers the target there: the caller's coordinates are off.
pub(crate) fn outside_point_refusal(pid: u32, hwnd: u64, (x, y): (i32, i32)) -> Refusal {
    let detail = format!("the screen point ({x}, {y}) is outside the target window");
    Refusal::new(RefusalCode::InvalidArguments, detail)
        .reason("point_outside_window")
        .target(pid, hwnd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::os::Effect;
    use std::cell::Cell;

    const EXPLORER_PID: u32 = 1000;
    const CHROME_PID: u32 = 2000;
    const APP_PID: u32 = 3000;

    const PROGMAN: u64 = 0x1000;
    const WORKER_W: u64 = 0x1001;
    const CABINET: u64 = 0x1002;
    const TASKBAR: u64 = 0x1003;
    const MENU: u64 = 0x1004;
    const CHROME: u64 = 0x2000;
    const APP_MAIN: u64 = 0x3000;
    const APP_SIBLING: u64 = 0x3001;
    const APP_DIALOG: u64 = 0x3002;
    const APP_POPUP: u64 = 0x3003;

    fn target(root: u64, pid: u32, is_shell_window: bool) -> ClickTarget {
        ClickTarget {
            root,
            pid,
            is_shell_window,
        }
    }

    fn hit<'a>(root: u64, pid: u32, class_name: &'a str) -> PointHit<'a> {
        PointHit {
            root,
            pid: Some(pid),
            visible: true,
            class_name,
            has_shell_defview: false,
            active_menu_owner: None,
        }
    }

    fn no_owner(_: u64) -> Option<(u64, u32)> {
        None
    }

    #[test]
    fn covered_progman_desktop_icon_is_refused() {
        let desktop = target(PROGMAN, EXPLORER_PID, true);
        // Maximized foreign browser covering the desktop while Progman holds focus.
        assert_eq!(
            decide_click_hit(
                desktop,
                Some(EXPLORER_PID),
                Some(EXPLORER_PID),
                hit(CHROME, CHROME_PID, "Chrome_WidgetWin_1"),
                no_owner,
            ),
            ClickHitDecision::Occluded { cover: CHROME }
        );
        // Same-PID unowned File Explorer window covering the desktop.
        assert_eq!(
            decide_click_hit(
                desktop,
                Some(EXPLORER_PID),
                Some(EXPLORER_PID),
                hit(CABINET, EXPLORER_PID, "CabinetWClass"),
                no_owner,
            ),
            ClickHitDecision::Occluded { cover: CABINET }
        );
        // Same-PID unowned taskbar covering the desktop.
        assert_eq!(
            decide_click_hit(
                desktop,
                Some(EXPLORER_PID),
                Some(EXPLORER_PID),
                hit(TASKBAR, EXPLORER_PID, "Shell_TrayWnd"),
                no_owner,
            ),
            ClickHitDecision::Occluded { cover: TASKBAR }
        );
    }

    #[test]
    fn covered_workerw_desktop_icon_is_refused() {
        let desktop = target(WORKER_W, EXPLORER_PID, false);
        assert_eq!(
            decide_click_hit(
                desktop,
                Some(EXPLORER_PID),
                Some(EXPLORER_PID),
                hit(CHROME, CHROME_PID, "Chrome_WidgetWin_1"),
                no_owner,
            ),
            ClickHitDecision::Occluded { cover: CHROME }
        );
        assert_eq!(
            decide_click_hit(
                desktop,
                Some(EXPLORER_PID),
                Some(EXPLORER_PID),
                hit(CABINET, EXPLORER_PID, "CabinetWClass"),
                no_owner,
            ),
            ClickHitDecision::Occluded { cover: CABINET }
        );
    }

    #[test]
    fn uncovered_desktop_progman_and_workerw_are_allowed() {
        let progman = target(PROGMAN, EXPLORER_PID, true);
        // Direct Progman -> SHELLDLL_DefView -> SysListView32 (root is Progman).
        assert_eq!(
            decide_click_hit(
                progman,
                Some(EXPLORER_PID),
                Some(EXPLORER_PID),
                hit(PROGMAN, EXPLORER_PID, "Progman"),
                no_owner,
            ),
            ClickHitDecision::Allow
        );
        // Direct WorkerW target, uncovered.
        let worker = target(WORKER_W, EXPLORER_PID, false);
        assert_eq!(
            decide_click_hit(
                worker,
                Some(EXPLORER_PID),
                Some(EXPLORER_PID),
                hit(WORKER_W, EXPLORER_PID, "WorkerW"),
                no_owner,
            ),
            ClickHitDecision::Allow
        );
        // Progman shell window whose SHELLDLL_DefView is hosted in a sibling WorkerW.
        let mut companion = hit(WORKER_W, EXPLORER_PID, "WorkerW");
        companion.has_shell_defview = true;
        assert_eq!(
            decide_click_hit(
                progman,
                Some(EXPLORER_PID),
                Some(EXPLORER_PID),
                companion,
                no_owner,
            ),
            ClickHitDecision::Allow
        );
    }

    #[test]
    fn companion_workerw_requires_shell_window_same_pid_and_defview() {
        let progman = target(PROGMAN, EXPLORER_PID, true);
        // WorkerW without SHELLDLL_DefView (e.g. wallpaper/helper) is refused.
        assert_eq!(
            decide_click_hit(
                progman,
                Some(EXPLORER_PID),
                Some(EXPLORER_PID),
                hit(WORKER_W, EXPLORER_PID, "WorkerW"),
                no_owner,
            ),
            ClickHitDecision::Occluded { cover: WORKER_W }
        );
        // Foreign-PID WorkerW hosting SHELLDLL_DefView is refused.
        let mut foreign_worker = hit(WORKER_W, CHROME_PID, "WorkerW");
        foreign_worker.has_shell_defview = true;
        assert_eq!(
            decide_click_hit(
                progman,
                Some(EXPLORER_PID),
                Some(EXPLORER_PID),
                foreign_worker,
                no_owner,
            ),
            ClickHitDecision::Occluded { cover: WORKER_W }
        );
        // Non-shell Explorer window (CabinetWClass) cannot match desktop WorkerW.
        let cabinet = target(CABINET, EXPLORER_PID, false);
        let mut companion = hit(WORKER_W, EXPLORER_PID, "WorkerW");
        companion.has_shell_defview = true;
        assert_eq!(
            decide_click_hit(
                cabinet,
                Some(EXPLORER_PID),
                Some(EXPLORER_PID),
                companion,
                no_owner,
            ),
            ClickHitDecision::Occluded { cover: WORKER_W }
        );
    }

    #[test]
    fn normal_window_uncovered_covered_and_sibling_cases() {
        let main = target(APP_MAIN, APP_PID, false);
        assert_eq!(
            decide_click_hit(
                main,
                Some(APP_PID),
                Some(APP_PID),
                hit(APP_MAIN, APP_PID, "HwndWrapper[App]"),
                no_owner,
            ),
            ClickHitDecision::Allow
        );
        // Always-on-top foreign window covering the foreground target.
        assert_eq!(
            decide_click_hit(
                main,
                Some(APP_PID),
                Some(APP_PID),
                hit(CHROME, CHROME_PID, "Chrome_WidgetWin_1"),
                no_owner,
            ),
            ClickHitDecision::Occluded { cover: CHROME }
        );
        // Unowned same-PID sibling window covering the target.
        assert_eq!(
            decide_click_hit(
                main,
                Some(APP_PID),
                Some(APP_PID),
                hit(APP_SIBLING, APP_PID, "HwndWrapper[App]"),
                no_owner,
            ),
            ClickHitDecision::Occluded { cover: APP_SIBLING }
        );
        // Invisible hit fails closed.
        let mut hidden = hit(APP_MAIN, APP_PID, "HwndWrapper[App]");
        hidden.visible = false;
        assert_eq!(
            decide_click_hit(main, Some(APP_PID), Some(APP_PID), hidden, no_owner),
            ClickHitDecision::Occluded { cover: APP_MAIN }
        );
        // Null WindowFromPoint fails closed.
        let empty = PointHit {
            root: 0,
            pid: None,
            visible: false,
            class_name: "",
            has_shell_defview: false,
            active_menu_owner: None,
        };
        assert_eq!(
            decide_click_hit(main, Some(APP_PID), Some(APP_PID), empty, no_owner),
            ClickHitDecision::Occluded { cover: 0 }
        );
    }

    #[test]
    fn owned_windows_must_stay_same_pid_and_acyclic() {
        let main = target(APP_MAIN, APP_PID, false);
        let owners = |hwnd| match hwnd {
            APP_POPUP => Some((APP_DIALOG, APP_PID)),
            APP_DIALOG => Some((APP_MAIN, APP_PID)),
            _ => None,
        };
        // Direct and transitive same-PID owned popups/dialogs are allowed.
        assert_eq!(
            decide_click_hit(
                main,
                Some(APP_PID),
                Some(APP_PID),
                hit(APP_DIALOG, APP_PID, "#32770"),
                owners,
            ),
            ClickHitDecision::Allow
        );
        assert_eq!(
            decide_click_hit(
                main,
                Some(APP_PID),
                Some(APP_PID),
                hit(APP_POPUP, APP_PID, "HwndWrapper[Popup]"),
                owners,
            ),
            ClickHitDecision::Allow
        );
        // Cross-PID hop in owner chain is rejected.
        let cross_pid_hop = |hwnd| match hwnd {
            APP_POPUP => Some((CHROME, CHROME_PID)),
            CHROME => Some((APP_MAIN, APP_PID)),
            _ => None,
        };
        assert_eq!(
            decide_click_hit(
                main,
                Some(APP_PID),
                Some(APP_PID),
                hit(APP_POPUP, APP_PID, "HwndWrapper[Popup]"),
                cross_pid_hop,
            ),
            ClickHitDecision::Occluded { cover: APP_POPUP }
        );
        // Foreign-PID window claiming ownership by target is rejected.
        assert_eq!(
            decide_click_hit(
                main,
                Some(APP_PID),
                Some(APP_PID),
                hit(CHROME, CHROME_PID, "#32770"),
                |_| Some((APP_MAIN, APP_PID)),
            ),
            ClickHitDecision::Occluded { cover: CHROME }
        );
        // Cycles terminate and fail closed.
        type OwnerLookup = fn(u64) -> Option<(u64, u32)>;
        let cycles: [OwnerLookup; 3] = [
            |h| (h == APP_POPUP).then_some((APP_POPUP, APP_PID)),
            |h| match h {
                APP_POPUP => Some((APP_DIALOG, APP_PID)),
                APP_DIALOG => Some((APP_POPUP, APP_PID)),
                _ => None,
            },
            |h| match h {
                APP_POPUP => Some((APP_DIALOG, APP_PID)),
                APP_DIALOG => Some((APP_SIBLING, APP_PID)),
                APP_SIBLING => Some((APP_DIALOG, APP_PID)),
                _ => None,
            },
        ];
        for cycle in cycles {
            assert_eq!(
                decide_click_hit(
                    main,
                    Some(APP_PID),
                    Some(APP_PID),
                    hit(APP_POPUP, APP_PID, "Popup"),
                    cycle,
                ),
                ClickHitDecision::Occluded { cover: APP_POPUP }
            );
        }
        // Owner chain longer than MAX_OWNER_CHAIN_DEPTH fails closed.
        let deep_target = target(1, APP_PID, false);
        let start = (MAX_OWNER_CHAIN_DEPTH as u64) + 2;
        assert_eq!(
            decide_click_hit(
                deep_target,
                Some(APP_PID),
                Some(APP_PID),
                hit(start, APP_PID, "Popup"),
                |h| (h > 1).then_some((h - 1, APP_PID)),
            ),
            ClickHitDecision::Occluded { cover: start }
        );
    }

    #[test]
    fn win32_menu_requires_matching_active_menu_owner() {
        let main = target(APP_MAIN, APP_PID, false);
        let owners = |h| (h == APP_DIALOG).then_some((APP_MAIN, APP_PID));

        // Direct target menu.
        let mut own_menu = hit(MENU, APP_PID, WIN32_MENU_CLASS);
        own_menu.active_menu_owner = Some(MenuOwner {
            root: APP_MAIN,
            pid: APP_PID,
            is_desktop_worker_host: false,
        });
        assert_eq!(
            decide_click_hit(main, Some(APP_PID), Some(APP_PID), own_menu, owners),
            ClickHitDecision::Allow
        );

        // Menu owned by an owned dialog of target.
        let mut dialog_menu = hit(MENU, APP_PID, WIN32_MENU_CLASS);
        dialog_menu.active_menu_owner = Some(MenuOwner {
            root: APP_DIALOG,
            pid: APP_PID,
            is_desktop_worker_host: false,
        });
        assert_eq!(
            decide_click_hit(main, Some(APP_PID), Some(APP_PID), dialog_menu, owners),
            ClickHitDecision::Allow
        );

        // Desktop context menu owned by companion WorkerW while Progman is targeted.
        let progman = target(PROGMAN, EXPLORER_PID, true);
        let mut desktop_menu = hit(MENU, EXPLORER_PID, WIN32_MENU_CLASS);
        desktop_menu.active_menu_owner = Some(MenuOwner {
            root: WORKER_W,
            pid: EXPLORER_PID,
            is_desktop_worker_host: true,
        });
        assert_eq!(
            decide_click_hit(
                progman,
                Some(EXPLORER_PID),
                Some(EXPLORER_PID),
                desktop_menu,
                no_owner,
            ),
            ClickHitDecision::Allow
        );

        // Same-PID File Explorer menu over Progman is rejected.
        let mut cabinet_menu = hit(MENU, EXPLORER_PID, WIN32_MENU_CLASS);
        cabinet_menu.active_menu_owner = Some(MenuOwner {
            root: CABINET,
            pid: EXPLORER_PID,
            is_desktop_worker_host: false,
        });
        assert_eq!(
            decide_click_hit(
                progman,
                Some(EXPLORER_PID),
                Some(EXPLORER_PID),
                cabinet_menu,
                no_owner,
            ),
            ClickHitDecision::Occluded { cover: MENU }
        );

        // #32768 window with no active menu owner is rejected.
        assert_eq!(
            decide_click_hit(
                main,
                Some(APP_PID),
                Some(APP_PID),
                hit(MENU, APP_PID, WIN32_MENU_CLASS),
                owners,
            ),
            ClickHitDecision::Occluded { cover: MENU }
        );

        // Class name prefix check: "#327689" is not a Win32 menu.
        let mut fake_menu = hit(MENU, APP_PID, "#327689");
        fake_menu.active_menu_owner = own_menu.active_menu_owner;
        assert_eq!(
            decide_click_hit(main, Some(APP_PID), Some(APP_PID), fake_menu, owners),
            ClickHitDecision::Occluded { cover: MENU }
        );
    }

    #[test]
    fn closed_or_recycled_target_never_falls_through_to_prior_owner() {
        let dialog = target(APP_DIALOG, APP_PID, false);
        // Even if the prior owner sits directly beneath the click point, a gone
        // target returns TargetUnavailable rather than Allow.
        assert_eq!(
            decide_click_hit(dialog, None, None, hit(APP_MAIN, APP_PID, "Main"), no_owner),
            ClickHitDecision::TargetUnavailable
        );
        // Recycled HWND owned by another PID.
        assert_eq!(
            decide_click_hit(
                dialog,
                Some(CHROME_PID),
                Some(CHROME_PID),
                hit(APP_DIALOG, CHROME_PID, "Chrome_WidgetWin_1"),
                no_owner,
            ),
            ClickHitDecision::TargetUnavailable
        );
    }

    #[test]
    fn hosted_child_matches_its_frame_root_until_it_exits() {
        const HOST_PID: u32 = 4000;
        const FRAME: u64 = 0x4000;
        let core_window = target(FRAME, APP_PID, false);
        assert_eq!(
            decide_click_hit(
                core_window,
                Some(APP_PID),
                Some(HOST_PID),
                hit(FRAME, HOST_PID, "ApplicationFrameWindow"),
                no_owner,
            ),
            ClickHitDecision::Allow
        );
        assert_eq!(
            decide_click_hit(
                core_window,
                None,
                Some(HOST_PID),
                hit(FRAME, HOST_PID, "ApplicationFrameWindow"),
                no_owner,
            ),
            ClickHitDecision::TargetUnavailable
        );
    }

    #[test]
    fn wait_retries_only_occlusion_and_keeps_latest_cover() {
        // Immediate allow executes once.
        let calls = Cell::new(0);
        let res = wait_for_click_hit::<&str>(
            || Ok(()),
            || {
                calls.set(calls.get() + 1);
                ClickHitDecision::Allow
            },
            |step| step(),
        );
        assert_eq!(res, Ok(ClickHitDecision::Allow));
        assert_eq!(calls.get(), 1);

        // Transient occlusion clears on the second poll.
        let mut sequence = [
            ClickHitDecision::Occluded { cover: CHROME },
            ClickHitDecision::Allow,
        ]
        .into_iter();
        let res = wait_for_click_hit::<&str>(
            || Ok(()),
            || sequence.next().unwrap(),
            |step| (0..5).find_map(|_| step()),
        );
        assert_eq!(res, Ok(ClickHitDecision::Allow));

        // Persistent occlusion times out with the most recent cover handle.
        let mut covers = [
            ClickHitDecision::Occluded { cover: CHROME },
            ClickHitDecision::Occluded { cover: CABINET },
        ]
        .into_iter();
        let res = wait_for_click_hit::<&str>(
            || Ok(()),
            || covers.next().unwrap(),
            |step| {
                assert!(step().is_none());
                assert!(step().is_none());
                None
            },
        );
        assert_eq!(res, Ok(ClickHitDecision::Occluded { cover: CABINET }));

        // TargetUnavailable stops immediately without retrying.
        let calls = Cell::new(0);
        let res = wait_for_click_hit::<&str>(
            || Ok(()),
            || {
                calls.set(calls.get() + 1);
                ClickHitDecision::TargetUnavailable
            },
            |step| (0..5).find_map(|_| step()),
        );
        assert_eq!(res, Ok(ClickHitDecision::TargetUnavailable));
        assert_eq!(calls.get(), 1);

        // Dispatch interruption aborts immediately before probing.
        let calls = Cell::new(0);
        let res = wait_for_click_hit::<&str>(
            || Err("interrupted"),
            || {
                calls.set(calls.get() + 1);
                ClickHitDecision::Allow
            },
            |step| step(),
        );
        assert_eq!(res, Err("interrupted"));
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn a_point_outside_the_target_is_reported_as_a_bad_coordinate() {
        let refusal = outside_point_refusal(APP_PID, APP_MAIN, (5148, 770));
        let fault = refusal.fault().unwrap();
        assert_eq!(fault.code, RefusalCode::InvalidArguments);
        assert_eq!(fault.reason, Some("point_outside_window"));
        assert_eq!(fault.effect, Effect::Refused);
        assert_eq!(fault.target, (Some(APP_PID), Some(APP_MAIN)));
        assert!(refusal.to_string().contains("(5148, 770)"), "{refusal}");
    }

    #[test]
    fn occluded_refusal_uses_target_occluded_with_no_escalation() {
        let covered = occluded_click_refusal(
            EXPLORER_PID,
            PROGMAN,
            (50, 80),
            CHROME,
            Some("Page - Chrome (chrome.exe)"),
        );
        let fault = covered.fault().unwrap();
        assert_eq!(fault.code, RefusalCode::TargetOccluded);
        assert_eq!(fault.effect, Effect::Refused);
        assert_eq!(fault.escalation, None);
        assert_eq!(fault.target, (Some(EXPLORER_PID), Some(PROGMAN)));
        assert_eq!(
            covered.to_string(),
            "target_occluded: Page - Chrome (chrome.exe) covers the click point (50, 80). Nothing was done."
        );

        let untitled = occluded_click_refusal(
            EXPLORER_PID,
            PROGMAN,
            (10, 20),
            TASKBAR,
            Some(" (explorer.exe)"),
        );
        assert_eq!(
            untitled.fault().unwrap().detail,
            "(explorer.exe) covers the click point (10, 20)"
        );

        let blank_label =
            occluded_click_refusal(EXPLORER_PID, PROGMAN, (10, 20), TASKBAR, Some("   "));
        assert_eq!(
            blank_label.fault().unwrap().detail,
            "another window covers the click point (10, 20)"
        );

        let empty = occluded_click_refusal(EXPLORER_PID, PROGMAN, (10, 20), 0, None);
        assert_eq!(
            empty.fault().unwrap().detail,
            "no window is at the click point (10, 20)"
        );
    }
}

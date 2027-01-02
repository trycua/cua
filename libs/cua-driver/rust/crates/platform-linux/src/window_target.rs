// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which window of a process a call means when it names only the pid.

use cua_driver_core::window_target::{WindowOwnerLookup, WindowTargetCandidate};

fn window_target_candidates_for_pid(
    windows: impl IntoIterator<Item = crate::x11::WindowInfo>,
    pid: u32,
) -> Vec<WindowTargetCandidate> {
    windows
        .into_iter()
        .filter(|window| window.pid == Some(pid))
        .map(|window| WindowTargetCandidate {
            window_id: window.xid,
            transient_for: (!crate::wayland::is_wayland())
                .then(|| crate::x11::transient_for(window.xid))
                .flatten(),
            title: window.title,
            app_name: Some(window.app_name),
            is_on_screen: window.is_on_screen,
        })
        .collect()
}

pub(crate) fn pid_window_target_candidates(pid: i64) -> Vec<WindowTargetCandidate> {
    let Ok(pid) = u32::try_from(pid) else {
        return Vec::new();
    };
    window_target_candidates_for_pid(crate::wayland::list_windows_dispatch(Some(pid)), pid)
}

/// Classify ownership of `window_id` from a checked Wayland window listing.
/// Distinguishes confirmed missing windows (`NotFound`) from live windows
/// without PID metadata (`Unattributed`) and transient listing failures
/// (`Unavailable`).
fn wayland_window_owner_from_listing(
    listing: anyhow::Result<Vec<crate::x11::WindowInfo>>,
    window_id: u64,
) -> WindowOwnerLookup {
    match listing {
        Err(error) => WindowOwnerLookup::Unavailable(error.to_string()),
        Ok(windows) => match windows.into_iter().find(|window| window.xid == window_id) {
            Some(window) => match window.pid.filter(|&pid| pid != 0) {
                Some(pid) => WindowOwnerLookup::Owned(pid),
                None => WindowOwnerLookup::Unattributed,
            },
            None => WindowOwnerLookup::NotFound,
        },
    }
}

/// Resolve the owning PID of a live window ID across Wayland and X11 without
/// conflating live unattributed windows or transient enumeration errors with
/// confirmed missing windows.
pub(crate) fn window_owner_lookup(window_id: u64, expected_pid: Option<u32>) -> WindowOwnerLookup {
    if crate::wayland::is_wayland() {
        return wayland_window_owner_from_listing(
            crate::wayland::list_windows_checked(None),
            window_id,
        );
    }
    crate::x11::window_owner_lookup(window_id, expected_pid)
}

/// Topmost on-screen window of `pid` covering a desktop-frame point.
pub(crate) fn at_point(pid: i64, x: f64, y: f64) -> Option<u64> {
    let pid = u32::try_from(pid).ok()?;
    let (x, y) = match crate::wayland::ipc_layout().ok()? {
        Some(layout) => (x + f64::from(layout.frame.x), y + f64::from(layout.frame.y)),
        None => (x, y),
    };
    topmost_window_at(&crate::wayland::list_windows_dispatch(Some(pid)), pid, x, y)
}

/// The pid's topmost on-screen window containing screen point `(sx, sy)`:
/// the highest `z_index` (bottom-to-top stacking position) wins, so an
/// app's own dialog beats the main window it covers. Windows without a
/// stacking position rank lowest.
fn topmost_window_at(
    windows: &[crate::x11::WindowInfo],
    pid: u32,
    sx: f64,
    sy: f64,
) -> Option<u64> {
    windows
        .iter()
        .filter(|w| w.pid == Some(pid) && w.is_on_screen && w.width > 0 && w.height > 0)
        .filter(|w| {
            sx >= f64::from(w.x)
                && sy >= f64::from(w.y)
                && sx < f64::from(w.x) + f64::from(w.width)
                && sy < f64::from(w.y) + f64::from(w.height)
        })
        .max_by_key(|w| w.z_index.map(|z| z as i64).unwrap_or(-1))
        .map(|w| w.xid)
}

/// The window a pid-only keyboard action means in a multi-window app: the
/// pid's window that holds the core focus, else its topmost transient dialog,
/// else the WM's active window when it is the pid's, else the largest mapped
/// toplevel (see [`crate::x11::pick_pid_window`]). A dialog the app just
/// opened therefore receives the following `type_text` / `press_key` even
/// while the main window is still the WM's active window.
pub(crate) fn fallback(pid: i64, _keyboard: bool) -> Option<u64> {
    let pid = u32::try_from(pid).ok()?;
    if let Some(window) = crate::wayland::compositor::window_in_use(pid) {
        return window;
    }
    // A tooltip stacks highest but never takes the keyboard.
    let windows: Vec<crate::x11::WindowInfo> =
        crate::wayland::without_popups(crate::wayland::list_windows_dispatch(Some(pid)))
            .into_iter()
            .filter(|w| w.pid == Some(pid))
            .collect();
    if crate::wayland::is_wayland() {
        return topmost_on_screen_window(&windows);
    }
    let ids: Vec<u64> = windows.iter().map(|w| w.xid).collect();
    crate::x11::pick_pid_window(
        &windows,
        crate::x11::focused_window_among(&ids),
        crate::x11::transient_for,
        crate::x11::active_window(),
    )
}

/// The only on-screen window, else the highest stacking position. Without one,
/// several on-screen windows stay unresolved: list order is not stacking.
fn topmost_on_screen_window(windows: &[crate::x11::WindowInfo]) -> Option<u64> {
    let on_screen: Vec<_> = windows.iter().filter(|w| w.is_on_screen).collect();
    if let [only] = on_screen.as_slice() {
        return Some(only.xid);
    }
    on_screen
        .iter()
        .filter_map(|w| Some((w.z_index?, w.xid)))
        .max()
        .map(|(_, xid)| xid)
}

#[cfg(test)]
mod pid_window_resolver_tests {
    use super::*;

    fn win(xid: u64, z: Option<usize>, on_screen: bool, w: u32, h: u32) -> crate::x11::WindowInfo {
        crate::x11::WindowInfo {
            xid,
            pid: Some(7),
            app_name: "gimp".into(),
            title: format!("w{xid}"),
            is_on_screen: on_screen,
            z_index: z,
            x: 0,
            y: 0,
            width: w,
            height: h,
        }
    }

    #[test]
    fn point_resolver_prefers_the_topmost_window_by_stacking_position() {
        // Main window listed last (as `_NET_CLIENT_LIST_STACKING` bottom-up
        // enumeration does when a dialog sits above it); the dialog wins.
        let dialog = crate::x11::WindowInfo {
            z_index: Some(5),
            ..win(2, None, true, 400, 300)
        };
        let main = crate::x11::WindowInfo {
            z_index: Some(3),
            ..win(1, None, true, 1920, 1080)
        };
        assert_eq!(
            topmost_window_at(&[main.clone(), dialog.clone()], 7, 100.0, 100.0),
            Some(2)
        );
        assert_eq!(topmost_window_at(&[dialog, main], 7, 100.0, 100.0), Some(2));
    }

    #[test]
    fn point_resolver_ignores_windows_without_a_stacking_position_when_one_has_it() {
        let ranked = win(2, Some(0), true, 400, 300);
        let unranked = win(1, None, true, 1920, 1080);
        assert_eq!(
            topmost_window_at(&[ranked, unranked], 7, 10.0, 10.0),
            Some(2)
        );
    }

    #[test]
    fn a_kwin_popup_is_a_point_target_but_not_a_pid_only_default() {
        let popup = crate::wayland::kwin_capture::register_popup("pid-default-popup", "main");
        let windows = vec![
            win(1, Some(1), true, 800, 600),
            win(2, Some(2), true, 400, 300),
            win(popup, Some(9), true, 100, 20),
        ];
        assert_eq!(topmost_window_at(&windows, 7, 10.0, 10.0), Some(popup));
        assert_eq!(
            topmost_on_screen_window(&crate::wayland::without_popups(windows)),
            Some(2)
        );
    }

    #[test]
    fn pid_only_resolver_orders_focus_then_dialog_then_active_then_largest() {
        let main = win(1, Some(1), true, 1920, 1080);
        let dialog = win(2, Some(2), true, 400, 300);
        let dock = win(3, Some(0), true, 200, 900);
        let hidden = win(4, None, false, 3000, 3000);
        let windows = vec![main, dialog, dock, hidden];
        let transient = |xid: u64| (xid == 2).then_some(1u64);
        // 1. core focus inside the pid wins outright (even over a dialog).
        assert_eq!(
            crate::x11::pick_pid_window(&windows, Some(3), transient, Some(1)),
            Some(3)
        );
        // 2. no focus in the pid: its topmost transient dialog.
        assert_eq!(
            crate::x11::pick_pid_window(&windows, None, transient, Some(1)),
            Some(2)
        );
        // 3. no dialog: the WM's active window when it is the pid's.
        assert_eq!(
            crate::x11::pick_pid_window(&windows, None, |_| None, Some(3)),
            Some(3)
        );
        // 4. otherwise the largest mapped toplevel (never the unmapped one).
        assert_eq!(
            crate::x11::pick_pid_window(&windows, None, |_| None, None),
            Some(1)
        );
        assert_eq!(
            crate::x11::pick_pid_window(&windows, None, |_| None, Some(99)),
            Some(1)
        );
        // A focused window that is not the pid's is ignored.
        assert_eq!(
            crate::x11::pick_pid_window(&windows, Some(42), |_| None, None),
            Some(1)
        );
    }

    #[test]
    fn wayland_fallback_needs_a_stacking_position_to_choose_among_on_screen_windows() {
        let hidden = win(3, Some(9), false, 800, 600);
        assert_eq!(
            topmost_on_screen_window(&[win(1, None, true, 800, 600), hidden.clone()]),
            Some(1)
        );
        assert_eq!(
            topmost_on_screen_window(&[win(1, None, true, 800, 600), win(2, None, true, 800, 600)]),
            None
        );
        assert_eq!(
            topmost_on_screen_window(&[
                win(1, Some(4), true, 800, 600),
                win(2, Some(2), true, 800, 600),
                win(4, None, true, 800, 600),
                hidden.clone()
            ]),
            Some(1)
        );
        assert_eq!(topmost_on_screen_window(&[hidden]), None);
    }

    #[test]
    fn pid_only_resolver_skips_unmapped_dialogs() {
        let main = win(1, Some(1), true, 800, 600);
        let unmapped_dialog = win(2, Some(2), false, 400, 300);
        let windows = vec![main, unmapped_dialog];
        assert_eq!(
            crate::x11::pick_pid_window(&windows, None, |xid| (xid == 2).then_some(1u64), None),
            Some(1)
        );
    }
}

#[cfg(test)]
mod pid_window_target_tests {
    use super::*;
    use cua_driver_core::window_target::{resolve_pid_window_target, PidWindowTargetResolution};

    fn window(xid: u64, pid: u32) -> crate::x11::WindowInfo {
        crate::x11::WindowInfo {
            xid,
            pid: Some(pid),
            app_name: "editor".into(),
            title: format!("Document {xid}"),
            is_on_screen: true,
            z_index: Some(1),
            x: 0,
            y: 0,
            width: 640,
            height: 480,
        }
    }

    #[test]
    fn same_pid_sibling_windows_are_ambiguous() {
        let candidates =
            window_target_candidates_for_pid([window(7, 42), window(8, 42), window(9, 99)], 42);
        assert!(matches!(
            resolve_pid_window_target(candidates),
            PidWindowTargetResolution::Ambiguous(windows)
                if windows.iter().map(|window| window.window_id).collect::<Vec<_>>() == [7, 8]
        ));
    }

    #[test]
    fn wayland_window_owner_distinguishes_owned_missing_pidless_and_listing_error() {
        let mut pidless = window(10, 42);
        pidless.pid = None;
        let mut zero_pid = window(11, 42);
        zero_pid.pid = Some(0);
        let listed = vec![window(7, 42), pidless, zero_pid];

        assert_eq!(
            wayland_window_owner_from_listing(Ok(listed.clone()), 7),
            WindowOwnerLookup::Owned(42)
        );
        assert_eq!(
            wayland_window_owner_from_listing(Ok(listed.clone()), 999),
            WindowOwnerLookup::NotFound
        );
        assert_eq!(
            wayland_window_owner_from_listing(Ok(listed.clone()), 10),
            WindowOwnerLookup::Unattributed
        );
        assert_eq!(
            wayland_window_owner_from_listing(Ok(listed), 11),
            WindowOwnerLookup::Unattributed
        );
        assert!(matches!(
            wayland_window_owner_from_listing(Err(anyhow::anyhow!("compositor IPC failed")), 7),
            WindowOwnerLookup::Unavailable(msg) if msg.contains("compositor IPC failed")
        ));
    }
}

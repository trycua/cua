// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which window a call that names only a process means.

use cua_driver_core::{
    os_backend::{BadArgument, Refusal},
    tool::Tool,
    window_target::{PidOnlyWindowTargetGuard, WindowTargetCandidate, WindowTargetCandidates},
};
use std::sync::Arc;

/// Whether the kernel has `pid`. `EPERM` still proves the process exists.
pub(crate) fn process_exists(pid: i32) -> bool {
    pid > 0
        && (unsafe { libc::kill(pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

/// The window server's id of the window a call names.
pub(crate) fn native_window_id(window_id: Option<u64>) -> Result<Option<u32>, Refusal> {
    let narrow = window_id.map(u32::try_from).transpose();
    narrow.map_err(|_| BadArgument::WindowIdOutOfRange.into())
}

pub(crate) fn pid_window_target_candidates(pid: i64) -> Vec<WindowTargetCandidate> {
    let Ok(pid) = i32::try_from(pid) else {
        return Vec::new();
    };
    let enumeration = crate::windows::pid_layer0_windows(pid);
    let mut windows = enumeration.windows;
    crate::window_kind::classify(
        &mut windows,
        enumeration.current_space_id.is_some(),
        &enumeration.described,
        true,
    );
    window_target_candidates_for_pid(windows, pid)
}

/// Smallest edge, in points, of a window a pid-only action may mean. Below it
/// the window is a 0x0 or 1x1 helper surface, never a document or dialog.
const MIN_TARGET_EDGE_PT: f64 = 2.0;

/// Whether `window` is a window a pid-only action could mean: on screen and
/// of real size. LibreOffice's off-screen `VCL ImplGetDefaultWindow`, its
/// untitled off-screen helpers, and Chrome's closed omnibox popup are layer-0
/// windows WindowServer lists but no user can see, type into, or click.
fn is_visible_target(window: &crate::windows::WindowInfo) -> bool {
    window.is_on_screen
        && window.bounds.width >= MIN_TARGET_EDGE_PT
        && window.bounds.height >= MIN_TARGET_EDGE_PT
}

fn window_target_candidates_for_pid(
    windows: impl IntoIterator<Item = crate::windows::WindowInfo>,
    pid: i32,
) -> Vec<WindowTargetCandidate> {
    let mut windows: Vec<_> = windows
        .into_iter()
        .filter(|window| window.pid == pid)
        .collect();
    // A popup or an indicator is never what a call without a window means.
    if windows.iter().any(|window| window.kind.is_target()) {
        windows.retain(|window| window.kind.is_target());
    }
    // Only visible windows compete. When none is visible (the app is hidden,
    // its only window is minimized or on another Space) keep them all, so a
    // single real window still resolves and several still refuse.
    if windows.iter().any(is_visible_target) {
        windows.retain(is_visible_target);
    }
    windows
        .into_iter()
        .map(|window| WindowTargetCandidate {
            window_id: u64::from(window.window_id),
            transient_for: None,
            title: window.title,
            app_name: Some(window.app_name),
            is_on_screen: window.is_on_screen,
        })
        .collect()
}

/// The window a pid-only keyboard action means when several visible windows
/// remain: the app's key window (`AXFocusedWindow`), which is where AppKit
/// sends process-scoped key events anyway. `None` leaves the call refused.
fn pid_focused_window(pid: i64) -> Option<u64> {
    let pid = i32::try_from(pid).ok()?;
    crate::ax::bindings::focused_window_id_of_pid(pid).map(|window| u64::from(window.root))
}

pub(crate) fn pid_window_guarded<T: Tool + 'static>(
    tool: T,
    candidates: &WindowTargetCandidates,
) -> Box<dyn Tool> {
    Box::new(PidOnlyWindowTargetGuard::new(
        Box::new(tool),
        candidates.clone(),
    ))
}

/// [`pid_window_guarded`] for keyboard tools: when several visible windows
/// remain, a pid-only key goes to the app's key window, as AppKit would route
/// it, and the result names that window. Without a key window it still refuses.
pub(crate) fn pid_keyboard_guarded<T: Tool + 'static>(
    tool: T,
    candidates: &WindowTargetCandidates,
) -> Box<dyn Tool> {
    Box::new(
        PidOnlyWindowTargetGuard::new(Box::new(tool), candidates.clone())
            .with_fallback_resolver(Arc::new(pid_focused_window)),
    )
}
/// The window a pid-only call means: the app's focused window, else its
/// frontmost on-screen window.
pub(crate) fn default_window_for_pid(pid: i32) -> Option<u32> {
    let focused = crate::ax::bindings::focused_window_id_of_pid(pid).map(|window| window.root);
    focused.or_else(|| default_window_for_pid_in(&crate::windows::on_screen_descriptions(), pid))
}

fn default_window_for_pid_in(
    windows: &[crate::windows::WindowDescription],
    pid: i32,
) -> Option<u32> {
    windows
        .iter()
        .find(|window| {
            window.pid == pid
                && window.is_on_screen
                && window.layer == 0
                && window.bounds.width >= 2.0
                && window.bounds.height >= 2.0
        })
        .map(|window| window.window_id)
}
#[cfg(test)]
mod window_id_tests {
    #[test]
    fn native_window_conversion_never_discards_high_bits() {
        assert_eq!(super::native_window_id(None).unwrap(), None);
        assert_eq!(
            super::native_window_id(Some(u32::MAX as u64)).unwrap(),
            Some(u32::MAX)
        );
        assert!(super::native_window_id(Some((1_u64 << 32) | 7)).is_err());
    }

    #[test]
    fn default_window_for_pid_in_picks_frontmost_visible_layer0_window_at_least_2x2() {
        let desc = |window_id, pid, layer, is_on_screen, width, height| {
            crate::windows::WindowDescription {
                window_id,
                pid,
                app_name: "App".into(),
                title: String::new(),
                bounds: crate::windows::WindowBounds {
                    x: 0.0,
                    y: 0.0,
                    width,
                    height,
                },
                layer,
                is_on_screen,
                alpha: 1.0,
            }
        };
        let windows = [
            desc(1, 99, 0, true, 500.0, 400.0),
            desc(2, 42, 8, true, 500.0, 400.0),
            desc(3, 42, 0, false, 500.0, 400.0),
            desc(4, 42, 0, true, 1.0, 400.0),
            desc(5, 42, 0, true, 500.0, 1.0),
            desc(6, 42, 0, true, 2.0, 2.0),
            desc(7, 42, 0, true, 800.0, 600.0),
        ];
        assert_eq!(super::default_window_for_pid_in(&windows, 42), Some(6));
        assert_eq!(super::default_window_for_pid_in(&windows, 7), None);
    }
}

#[cfg(test)]
mod pid_window_target_tests {
    use super::*;
    use cua_driver_core::window_target::{resolve_pid_window_target, PidWindowTargetResolution};

    fn window(window_id: u32, pid: i32) -> crate::windows::WindowInfo {
        crate::windows::WindowInfo {
            window_id,
            pid,
            app_name: "Editor".into(),
            title: format!("Document {window_id}"),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 640.0,
                height: 480.0,
            },
            layer: 0,
            z_index: Some(1),
            is_on_screen: true,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
            kind: Default::default(),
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

    fn off_screen(
        mut window: crate::windows::WindowInfo,
        title: &str,
    ) -> crate::windows::WindowInfo {
        window.is_on_screen = false;
        window.title = title.into();
        window
    }

    #[test]
    fn off_screen_helpers_do_not_make_a_document_ambiguous() {
        // LibreOffice: the document plus `VCL ImplGetDefaultWindow` and an
        // untitled helper, both off screen (bench CDB-G03, CDB-S02).
        let candidates = window_target_candidates_for_pid(
            [
                window(1680, 42),
                off_screen(window(1679, 42), "VCL ImplGetDefaultWindow"),
                off_screen(window(1678, 42), ""),
            ],
            42,
        );
        assert!(matches!(
            resolve_pid_window_target(candidates),
            PidWindowTargetResolution::Resolved(window) if window.window_id == 1680
        ));
    }

    #[test]
    fn zero_size_windows_do_not_compete() {
        let mut helper = window(9, 42);
        helper.bounds.width = 0.0;
        helper.bounds.height = 0.0;
        let candidates = window_target_candidates_for_pid([window(7, 42), helper], 42);
        assert!(matches!(
            resolve_pid_window_target(candidates),
            PidWindowTargetResolution::Resolved(window) if window.window_id == 7
        ));
    }

    #[test]
    fn auxiliary_windows_do_not_make_a_document_ambiguous() {
        use cua_driver_contract::WindowKind::{ModalOrSheet, SharingIndicator, TransientPopup};
        let resolve = |kind| {
            let mut other = window(9, 42);
            other.kind = kind;
            let candidates = window_target_candidates_for_pid([other, window(7, 42)], 42);
            resolve_pid_window_target(candidates)
        };
        for kind in [SharingIndicator, TransientPopup] {
            assert!(matches!(
                resolve(kind),
                PidWindowTargetResolution::Resolved(window) if window.window_id == 7
            ));
        }
        assert!(matches!(
            resolve(ModalOrSheet),
            PidWindowTargetResolution::Ambiguous(_)
        ));
    }

    #[test]
    fn two_visible_documents_stay_ambiguous_despite_helpers() {
        let candidates = window_target_candidates_for_pid(
            [
                window(7, 42),
                window(8, 42),
                off_screen(window(9, 42), "VCL ImplGetDefaultWindow"),
            ],
            42,
        );
        assert!(matches!(
            resolve_pid_window_target(candidates),
            PidWindowTargetResolution::Ambiguous(windows)
                if windows.iter().map(|window| window.window_id).collect::<Vec<_>>() == [7, 8]
        ));
    }

    #[test]
    fn an_app_with_no_visible_window_keeps_its_windows() {
        // A hidden app or a minimized single window still resolves.
        let candidates = window_target_candidates_for_pid([off_screen(window(7, 42), "Doc")], 42);
        assert!(matches!(
            resolve_pid_window_target(candidates),
            PidWindowTargetResolution::Resolved(window) if window.window_id == 7
        ));
    }
}

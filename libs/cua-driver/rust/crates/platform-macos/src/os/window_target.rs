// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which window a call that names only a process means.

use cua_driver_core::{
    os_backend::{Refusal, RefusalCode},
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
    narrow.map_err(|_| Refusal::new(RefusalCode::InvalidArguments, "window_id is out of range"))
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

/// Whether a user can see `window`: LibreOffice and Chrome keep helper windows off screen or empty.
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
    // Without a visible window (a hidden or minimized app) all compete.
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

/// The app's key window, where AppKit sends its keys anyway.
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

/// [`pid_window_guarded`] for keyboard tools: several windows resolve to the app's key window.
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
                && window.bounds.width >= MIN_TARGET_EDGE_PT
                && window.bounds.height >= MIN_TARGET_EDGE_PT
        })
        .map(|window| window.window_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::{fixture, listed, WindowInfo};
    use cua_driver_contract::WindowKind::{ModalOrSheet, SharingIndicator, TransientPopup};
    use cua_driver_core::window_target::{resolve_pid_window_target, PidWindowTargetResolution};

    #[test]
    fn a_window_id_never_loses_its_high_bits() {
        assert_eq!(native_window_id(None).unwrap(), None);
        let widest = native_window_id(Some(u32::MAX.into())).unwrap();
        assert_eq!(widest, Some(u32::MAX));
        assert!(native_window_id(Some((1_u64 << 32) | 7)).is_err());
    }

    #[test]
    fn the_default_window_is_the_frontmost_visible_ordinary_one() {
        let mut windows = [
            fixture(1, 99, 0, [0.0, 0.0, 500.0, 400.0]),
            fixture(2, 42, 8, [0.0, 0.0, 500.0, 400.0]),
            fixture(3, 42, 0, [0.0, 0.0, 500.0, 400.0]),
            fixture(4, 42, 0, [0.0, 0.0, 1.0, 400.0]),
            fixture(5, 42, 0, [0.0, 0.0, 500.0, 1.0]),
            fixture(6, 42, 0, [0.0, 0.0, 2.0, 2.0]),
            fixture(7, 42, 0, [0.0, 0.0, 800.0, 600.0]),
        ];
        windows[2].is_on_screen = false;
        assert_eq!(default_window_for_pid_in(&windows, 42), Some(6));
        assert_eq!(default_window_for_pid_in(&windows, 7), None);
    }

    #[test]
    fn only_windows_a_user_can_act_on_compete() {
        let window = |id| listed(fixture(id, 42, 0, [0.0, 0.0, 640.0, 480.0]));
        let with = |id, change: fn(&mut WindowInfo)| {
            let mut window = window(id);
            change(&mut window);
            window
        };
        // LibreOffice keeps off-screen helper windows beside each document.
        let hidden = |id| with(id, |window| window.is_on_screen = false);
        let empty = with(9, |window| window.bounds.width = 0.0);
        let foreign = with(9, |window| window.pid = 99);
        let kind = |kind| {
            let mut window = window(9);
            window.kind = kind;
            window
        };
        for (windows, meant) in [
            (vec![window(7), window(8), foreign], vec![7, 8]),
            (vec![window(7), hidden(8), hidden(9)], vec![7]),
            (vec![window(7), window(8), hidden(9)], vec![7, 8]),
            (vec![window(7), empty], vec![7]),
            (vec![kind(SharingIndicator), window(7)], vec![7]),
            (vec![kind(TransientPopup), window(7)], vec![7]),
            (vec![kind(ModalOrSheet), window(7)], vec![9, 7]),
            // A hidden app, or one whose only window is minimized.
            (vec![hidden(7)], vec![7]),
        ] {
            let ids = |windows: &[WindowTargetCandidate]| {
                let ids = windows.iter().map(|window| window.window_id);
                ids.collect::<Vec<_>>()
            };
            let found = resolve_pid_window_target(window_target_candidates_for_pid(windows, 42));
            match found {
                PidWindowTargetResolution::Resolved(window) => {
                    assert_eq!([window.window_id], meant[..])
                }
                PidWindowTargetResolution::Ambiguous(windows) => assert_eq!(ids(&windows), meant),
                other => panic!("{other:?}"),
            }
        }
    }
}

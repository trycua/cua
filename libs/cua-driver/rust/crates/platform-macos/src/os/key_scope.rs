// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Keys go to a process, so the window a call names is made its key window for as long as they
//! take. Nothing is raised or activated.

use super::{gate::gate_refusal, refuse::windowserver_connection_refusal};
use crate::{
    ax::exact_target::AxWindowId,
    input::{
        appkit_activation::hold_active,
        pointer_toolkit::{self, PointerReadingToolkit},
        skylight::{self, KeyScopeEntryHints, WindowKeyScope},
    },
    windows::{FocusedElementStamp, OnScreenWindows, WindowDescription},
};
use cua_driver_core::{
    background_input::{refusal_codes, BackgroundAction, BackgroundRefusal},
    desktop_state::{desktop, spawn_blocking},
    os_backend::Refusal,
};

/// The app did not confirm the window as its key window: no key was sent,
/// none could be proven to reach it.
pub(crate) const WINDOW_NOT_KEY: &str = "window_not_key";

/// The action class for keys to a window. With the focus-record transport a second window of the
/// app is not ambiguous; without it the caller's `generic` class applies.
pub(crate) fn window_keyboard_action(generic: BackgroundAction) -> BackgroundAction {
    if skylight::is_focus_without_raise_available() {
        BackgroundAction::ExactWindowKeys
    } else {
        generic
    }
}

/// What the call already read, each with the desktop revision it is good for.
#[derive(Default)]
pub(crate) struct KeyScopeHints {
    pub(crate) focused_window: Option<(AxWindowId, u64)>,
    pub(crate) focused_element_window: Option<(Option<u32>, FocusedElementStamp)>,
    pub(crate) on_screen: Option<OnScreenWindows>,
}

fn validate_on_screen_hint(
    on_screen: &mut OnScreenWindows,
    snap: cua_driver_core::desktop_state::DesktopSnapshot,
) -> Option<&[WindowDescription]> {
    if snap.connected {
        on_screen.clear_if_stale_for_snapshot(snap);
        on_screen.as_deref()
    } else {
        on_screen.clear();
        None
    }
}

/// Blocks. `Ok(None)` when no window is addressed or the SPIs are missing:
/// keys go where they always did. `Err` says why no key may be posted.
pub(crate) fn key_scope(
    pid: i32,
    window_id: Option<u32>,
) -> Result<Option<WindowKeyScope>, String> {
    let Some(wid) = window_id else {
        return Ok(None);
    };
    enter(pid, wid, KeyScopeHints::default())
}

fn enter(pid: i32, wid: u32, hints: KeyScopeHints) -> Result<Option<WindowKeyScope>, String> {
    if !skylight::is_focus_without_raise_available() {
        return Ok(None);
    }
    // GTK 3 on Quartz routes keys only while its app counts itself active.
    let toolkit = pointer_toolkit::detect(pid);
    let activation = (toolkit == Some(PointerReadingToolkit::GdkQuartz))
        .then(|| hold_active(pid, wid))
        .transpose()?;
    let mut on_screen = hints.on_screen.unwrap_or_default();
    let entry = if activation.is_some() {
        KeyScopeEntryHints::default()
    } else {
        let now = desktop().snapshot();
        let observer = u32::try_from(pid)
            .ok()
            .and_then(crate::events::active_focused_element_observer_state);
        let focused_window = hints
            .focused_window
            .and_then(|(window, epoch)| (now.connected && now.epoch == epoch).then_some(window));
        let focused_element_window = hints.focused_element_window.and_then(|(window, stamp)| {
            stamp
                .matches(pid, now.connected, now.epoch, observer)
                .then_some(window)
        });
        KeyScopeEntryHints {
            focused_window,
            focused_element_window,
            on_screen: validate_on_screen_hint(&mut on_screen, now),
            allow_primed_cache: true,
        }
    };
    let mut scope = skylight::enter_exact_window_key_with_hints(pid, wid, entry)?;
    if let Some(lease) = activation {
        scope.hold_activation(lease);
    }
    Ok(Some(scope))
}

/// [`key_scope`] off the runtime, with an unconfirmed key window as a refusal.
/// Foreground requests and pid-only calls hold no scope.
pub(crate) async fn acquire_key_scope(
    pid: i32,
    window_id: Option<u32>,
    foreground: bool,
    hints: KeyScopeHints,
) -> Result<Option<WindowKeyScope>, Refusal> {
    let Some(wid) = window_id.filter(|_| !foreground) else {
        return Ok(None);
    };
    let entered = spawn_blocking(move || enter_or_refuse(pid, wid, hints)).await;
    entered.unwrap_or_else(|error| Err(Refusal::task(error)))
}

/// Blocking [`acquire_key_scope`] for a background window, for callers that
/// already run off the runtime.
pub(crate) fn key_scope_or_refusal(pid: i32, wid: u32) -> Result<Option<WindowKeyScope>, Refusal> {
    enter_or_refuse(pid, wid, KeyScopeHints::default())
}

fn enter_or_refuse(
    pid: i32,
    wid: u32,
    hints: KeyScopeHints,
) -> Result<Option<WindowKeyScope>, Refusal> {
    enter(pid, wid, hints).map_err(|reason| {
        if skylight::windowserver_connection_invalid() {
            return windowserver_connection_refusal(pid, Some(wid));
        }
        let refusal = BackgroundRefusal {
            code: WINDOW_NOT_KEY,
            reason,
            advice: Some("foreground"),
        };
        gate_refusal(pid, wid, refusal)
    })
}

/// Whether the session still is locked and the window its pid's only one on screen. Checked before
/// every key.
pub(crate) fn locked_keys_may_send(pid: i32, window_id: u32) -> bool {
    crate::session::screen_locked_fresh()
        && crate::ax::exact_target::locked_on_screen_siblings(
            window_id,
            crate::windows::pid_on_screen_windows_any_layer(pid),
        ) == Some(0)
}

/// Stops `locked_input` keys that [`locked_keys_may_send`] no longer allows.
pub(crate) const LOCKED_KEYS_STOPPED: &str =
    "the screen unlocked, or another window of the app came on screen";

/// Refuses an `x`,`y` target under `locked_input`: the focus click is pointer
/// input, which the lock leaves blind.
pub(crate) fn locked_pixel_refusal(pid: i32, window_id: u32) -> Refusal {
    let refusal = BackgroundRefusal {
        code: refusal_codes::SCREEN_LOCKED,
        reason: "the focus click of x,y is pointer input, which the lock leaves blind".to_owned(),
        advice: None,
    };
    gate_refusal(pid, window_id, refusal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::fixture;

    #[test]
    fn a_window_list_is_reused_only_on_a_connected_desktop_that_did_not_change() {
        let make_snap = |connected: bool, windows_epoch: u64, epoch: u64| {
            cua_driver_core::desktop_state::DesktopSnapshot {
                connected,
                windows_epoch,
                epoch,
                ..Default::default()
            }
        };
        let window = fixture(7, 42, 0, [0.0, 0.0, 400.0, 300.0]);
        let mut windows = OnScreenWindows::from_captured(vec![window.clone()], (3, 7));
        let count = |windows: Option<&[_]>| windows.map(<[_]>::len);
        assert_eq!(
            count(validate_on_screen_hint(&mut windows, make_snap(true, 3, 7))),
            Some(1)
        );
        let mut unfed = windows.clone();
        assert!(validate_on_screen_hint(&mut unfed, make_snap(false, 3, 7)).is_none());
        assert!(unfed.as_deref().is_none());
        assert!(validate_on_screen_hint(&mut windows, make_snap(true, 4, 7)).is_none());

        let _serial = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let snap = make_snap(true, 3, 7);
        assert!(
            (0..50).any(|_| {
                let mut fenced =
                    OnScreenWindows::from_captured_fenced_for_test(vec![window.clone()], snap);
                count(validate_on_screen_hint(&mut fenced, snap)) == Some(1)
            }),
            "undisturbed fenced hint with matching snapshot must validate"
        );
        let bumps: &[(&str, fn())] = &[
            ("ax_callback_epoch", crate::events::bump_ax_callback_epoch),
            ("frontmost_gen", crate::apps::invalidate_frontmost_pid_cache),
            (
                "display_gen",
                crate::os::screen::report_display_change_for_test,
            ),
            ("space_gen", crate::input::skylight::invalidate_space_cache),
            (
                "all_generation",
                crate::windows::invalidate_window_description_cache,
            ),
        ];
        for (name, bump) in bumps {
            let mut fenced =
                OnScreenWindows::from_captured_fenced_for_test(vec![window.clone()], snap);
            bump();
            assert!(
                validate_on_screen_hint(&mut fenced, snap).is_none(),
                "validate_on_screen_hint must reject fenced hint after {name} drifts"
            );
            assert!(fenced.as_deref().is_none());
        }
        let mut fenced = OnScreenWindows::from_captured_fenced_for_test(vec![window.clone()], snap);
        crate::windows::invalidate_window_description(7);
        assert!(
            validate_on_screen_hint(&mut fenced, snap).is_none(),
            "validate_on_screen_hint must reject fenced hint after window_event_seq drifts"
        );
        assert!(fenced.as_deref().is_none());

        let mut fenced_disconnected =
            OnScreenWindows::from_captured_fenced_for_test(vec![window], snap);
        assert!(
            validate_on_screen_hint(&mut fenced_disconnected, make_snap(false, 3, 7)).is_none()
        );
        assert!(fenced_disconnected.as_deref().is_none());
    }
}

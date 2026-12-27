// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Keys go to a process, so the window a call names is made the app's key
//! window, confirmed, for as long as they take. Nothing is raised or
//! activated.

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
use std::time::Instant;

/// The app did not confirm the window as its key window: no key was sent,
/// none could be proven to reach it.
pub(crate) const WINDOW_NOT_KEY: &str = "window_not_key";

/// The keyboard action class for a window-addressed background key or text
/// request. When the focus-record transport exists the exact window is made
/// the app's key window for the duration of the post, so a second same-pid
/// window is not ambiguous. Without it the caller's fail-closed `generic`
/// class applies.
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
    connected: bool,
    windows_epoch: u64,
    epoch: u64,
) -> Option<&[WindowDescription]> {
    if connected {
        on_screen.clear_if_stale((windows_epoch, epoch));
        on_screen.as_deref()
    } else {
        on_screen.clear();
        None
    }
}

/// How long the steps of a scope took, for the log.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct KeyScopeTimings {
    pub(crate) toolkit_detect_ms: u64,
    pub(crate) key_scope_enter_ms: u64,
}

type Scoped = (Option<WindowKeyScope>, KeyScopeTimings);

/// Blocks. `Ok(None)` when no window is addressed or the SPIs are missing:
/// keys go where they always did. `Err` says why no key may be posted.
pub(crate) fn key_scope(
    pid: i32,
    window_id: Option<u32>,
) -> Result<Option<WindowKeyScope>, String> {
    let Some(wid) = window_id else {
        return Ok(None);
    };
    enter(pid, wid, KeyScopeHints::default()).map(|(scope, _)| scope)
}

fn enter(pid: i32, wid: u32, hints: KeyScopeHints) -> Result<Scoped, String> {
    let mut timings = KeyScopeTimings::default();
    if !skylight::is_focus_without_raise_available() {
        return Ok((None, timings));
    }
    // GTK 3 on Quartz routes keys through the window of the event only while
    // `NSApp` is active, so its app is told it is active (without being
    // raised) before its window is made key.
    let toolkit_started = Instant::now();
    let toolkit = pointer_toolkit::detect(pid);
    timings.toolkit_detect_ms = duration_ms(toolkit_started);
    let enter_started = Instant::now();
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
            on_screen: validate_on_screen_hint(
                &mut on_screen,
                now.connected,
                now.windows_epoch,
                now.epoch,
            ),
            allow_primed_cache: true,
        }
    };
    let mut scope = skylight::enter_exact_window_key_with_hints(pid, wid, entry)?;
    if let Some(lease) = activation {
        scope.hold_activation(lease);
    }
    timings.key_scope_enter_ms = duration_ms(enter_started);
    Ok((Some(scope), timings))
}

fn duration_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

/// [`key_scope`] off the runtime, with an unconfirmed key window as a refusal.
/// Foreground requests and pid-only calls hold no scope.
pub(crate) async fn acquire_key_scope(
    pid: i32,
    window_id: Option<u32>,
    foreground: bool,
) -> Result<Option<WindowKeyScope>, Refusal> {
    let scoped = acquire_key_scope_with_hints(pid, window_id, foreground, KeyScopeHints::default());
    scoped.await.map(|(scope, _)| scope)
}

pub(crate) async fn acquire_key_scope_with_hints(
    pid: i32,
    window_id: Option<u32>,
    foreground: bool,
    hints: KeyScopeHints,
) -> Result<Scoped, Refusal> {
    let Some(wid) = window_id.filter(|_| !foreground) else {
        return Ok((None, KeyScopeTimings::default()));
    };
    let entered = spawn_blocking(move || enter_or_refuse(pid, wid, hints)).await;
    entered.unwrap_or_else(|error| {
        Err(Refusal::failed(format!(
            "Could not prepare the key window for pid {pid}: {error}"
        )))
    })
}

/// Blocking [`acquire_key_scope`] for a background window, for callers that
/// already run off the runtime.
pub(crate) fn key_scope_or_refusal(pid: i32, wid: u32) -> Result<Option<WindowKeyScope>, Refusal> {
    enter_or_refuse(pid, wid, KeyScopeHints::default()).map(|(scope, _)| scope)
}

fn enter_or_refuse(pid: i32, wid: u32, hints: KeyScopeHints) -> Result<Scoped, Refusal> {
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

/// Under `locked_input`: the session is still locked and `window_id` is still
/// its pid's sole on-screen window, as the gate found it. Checked before every
/// key goes out, since a window can open or the Mac unlock mid-call.
pub(crate) fn locked_keys_may_send(pid: i32, window_id: u32) -> bool {
    crate::session::screen_locked_fresh()
        && crate::ax::exact_target::locked_on_screen_siblings(
            window_id,
            crate::windows::pid_on_screen_windows_any_layer(pid),
        ) == Some(0)
}

/// Stops `locked_input` keys that [`locked_keys_may_send`] no longer allows.
pub(crate) const LOCKED_KEYS_STOPPED: &str = "the screen unlocked, or another window of the app \
     came on screen, so no more keys were sent. Check a window screenshot, then retry \
     (without locked_input once unlocked)";

/// Refuses an `x`,`y` target under `locked_input`: the focus click is pointer
/// input, which the lock leaves blind.
pub(crate) fn locked_pixel_refusal(pid: i32, window_id: u32) -> Refusal {
    let refusal = BackgroundRefusal {
        code: refusal_codes::SCREEN_LOCKED,
        reason: "locked_input cannot focus by x,y: the focus click is pointer input, which the \
                 lock leaves blind. Address the window alone"
            .to_owned(),
        advice: None,
    };
    gate_refusal(pid, window_id, refusal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::WindowBounds;

    #[test]
    fn a_window_list_is_reused_only_on_a_connected_desktop_that_did_not_change() {
        let window = WindowDescription {
            window_id: 7,
            pid: 42,
            app_name: "Demo".into(),
            title: "Main".into(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            layer: 0,
            is_on_screen: true,
            alpha: 1.0,
        };
        let mut windows = OnScreenWindows::from_captured(vec![window], (3, 7));
        let count = |windows: Option<&[_]>| windows.map(<[_]>::len);
        assert_eq!(
            count(validate_on_screen_hint(&mut windows, true, 3, 7)),
            Some(1)
        );
        let mut unfed = windows.clone();
        assert!(validate_on_screen_hint(&mut unfed, false, 3, 7).is_none());
        assert!(unfed.as_deref().is_none());
        assert!(validate_on_screen_hint(&mut windows, true, 4, 7).is_none());
    }
}

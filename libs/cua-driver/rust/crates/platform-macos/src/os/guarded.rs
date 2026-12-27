// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One background action, and the user's focus around it.

use cua_driver_core::desktop_state::{spawn_blocking, UndoWatch};
use cua_driver_core::os_backend::Refusal;

use super::refuse::windowserver_connection_refusal;
use crate::apps;
use crate::events::{AxSignal, AxWait};
use crate::focus::key_focus::WindowStack;
use crate::input::skylight;
use crate::key_focus_guard::{stacked, KEY_FOCUS};
use crate::window_change_detector::{
    Changes, Snapshot as WindowChangeSnapshot, WindowChangeDetector,
};
use crate::windows::OnScreenWindows;
use cursor_overlay::{OverlayCommand, OVERLAY};

/// Runs one blocking input off the async runtime. An error, a panicked worker
/// included, becomes its refusal.
pub(super) async fn run_input<T: Send + 'static>(
    input: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, Refusal> {
    spawn_blocking(input)
        .await
        .unwrap_or_else(|error| Err(anyhow::anyhow!("task error: {error}")))
        .map_err(Refusal::from)
}

/// Run one blocking action while the user's app, `prior_front`, keeps the keyboard, and report the
/// windows it changed. The self-activation of `suppressed_pid` is undone.
pub(super) async fn run_guarded<T: Send + 'static>(
    suppressed_pid: Option<i32>,
    prior_front: Option<i32>,
    origin: &'static str,
    windows: &mut OnScreenWindows,
    action: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> (anyhow::Result<T>, Changes) {
    let mut owned = std::mem::take(windows);
    let read = spawn_blocking(move || {
        let snapshot = WindowChangeDetector::snapshot_with_windows(prior_front, &mut owned);
        (snapshot, owned)
    });
    let snapshot = match read.await {
        Ok((snapshot, owned)) => {
            *windows = owned;
            snapshot
        }
        Err(error) => {
            return (
                Err(anyhow::anyhow!("task error: {error}")),
                Changes::no_change(),
            )
        }
    };
    let stack = windows.as_deref().map(stacked);
    run_guarded_with_snapshot(suppressed_pid, prior_front, origin, snapshot, stack, action).await
}

/// [`run_guarded`] with a snapshot captured before.
pub(super) async fn run_guarded_with_snapshot<T: Send + 'static>(
    suppressed_pid: Option<i32>,
    prior_front: Option<i32>,
    origin: &'static str,
    snapshot: WindowChangeSnapshot,
    stack: Option<WindowStack>,
    action: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> (anyhow::Result<T>, Changes) {
    let guard = KEY_FOCUS
        .hold(suppressed_pid, prior_front, origin, stack)
        .await;
    let result = spawn_blocking(action)
        .await
        .unwrap_or_else(|error| Err(anyhow::anyhow!("task error: {error}")));
    guard.finish_async().await;
    apps::invalidate_frontmost_pid_cache();
    let changes = snapshot.detect_async().await;
    apps::invalidate_frontmost_pid_cache();
    (result, changes)
}

/// What the caller already read about a gesture's target, so that
/// [`BackgroundPixelFocus::enter`] does not read it again.
#[derive(Clone, Copy, Default)]
pub(super) struct KnownTarget {
    /// The frontmost app, as read just now.
    pub(super) front: Option<Option<i32>>,
    /// WindowServer said that the target window belongs to the target app.
    pub(super) owner_verified: bool,
    pub(super) focused_window: Option<u32>,
    /// Window id the caller already sent `PinAbove` for in this gesture.
    pub(super) pinned_window: Option<u32>,
}

/// The user's focus around one raw background pixel gesture (click, drag) on a
/// window made AppKit-key without raising it.
pub(super) struct BackgroundPixelFocus {
    undo: UndoWatch,
    pid: i32,
    wid: u32,
    prior_front: Option<i32>,
    prior_key_wid: Option<u32>,
    target_psn: Option<skylight::WindowPsn>,
    /// Whether the focus-without-raise recipe succeeded.
    pub(super) without_raise: bool,
}

impl BackgroundPixelFocus {
    /// Remember the user's key window, then make the target active without raising it: Chromium and
    /// remote-HID proxies such as iPhone Mirroring require that. The agent cursor is pinned above
    /// it again.
    pub(super) async fn enter(
        undo: UndoWatch,
        (pid, wid): (i32, u32),
        prior_front: Option<i32>,
        known: KnownTarget,
        cursor_key: &str,
        on_screen: OnScreenWindows,
    ) -> Result<Self, Refusal> {
        let focus = spawn_blocking(move || {
            let prior_key_wid = prior_front.filter(|prior| *prior != pid).and_then(|prior| {
                skylight::key_window_of_pid_with_windows(prior, on_screen.as_deref())
            });
            let (without_raise, target_psn) =
                crate::input::mouse::prepare_background_pixel_click_with_focus(
                    pid,
                    wid,
                    known.front,
                    known.owner_verified,
                    known.focused_window,
                );
            Self {
                undo,
                pid,
                wid,
                prior_front,
                prior_key_wid,
                target_psn,
                without_raise,
            }
        })
        .await
        .map_err(|error| {
            Refusal::failed(format!("the background activation task failed: {error}"))
        })?;
        if !focus.without_raise && skylight::windowserver_connection_invalid() {
            return Err(windowserver_connection_refusal(pid, Some(wid)));
        }
        if cua_driver_core::desktop_state::Dispatch::draw_cursor()
            && known.pinned_window != Some(wid)
        {
            OVERLAY.send(cursor_key, OverlayCommand::PinAbove(wid.into()));
        }
        Ok(focus)
    }

    /// Hand the user's frontmost app and key window back, off the runtime.
    pub(super) async fn restore(self) {
        apps::invalidate_frontmost_pid_cache();
        let _ = spawn_blocking(move || self.restore_blocking()).await;
    }

    /// Hand the user's frontmost app and key window back, by what is observed: the recipe can
    /// report a failure after activating the target, and the input can activate it too. Another app
    /// in front is left alone. Returns the front pid when nothing was changed after reading it.
    pub(super) fn restore_blocking(self) -> Option<i32> {
        let user = self.prior_front.filter(|user| *user != self.pid)?;
        // The input is only queued, and nothing reports that the target handled it, so an unchanged
        // front does not rule out an activation a moment later. Restoring at the first shift is no
        // better: the prologue causes one, and the target must handle the input while it is active.
        std::thread::sleep(std::time::Duration::from_millis(50));
        apps::invalidate_frontmost_pid_cache();
        let observed_front = apps::frontmost_pid_fresh();
        let reactivated = observed_front == Some(self.pid)
            && self
                .undo
                .may_undo(crate::hid_activity::user_switched_recently);
        let user_is_front = if reactivated {
            // The target announces that it lost the front.
            let wait = AxWait::arm(self.pid, &[AxSignal::Deactivated]);
            let _ = apps::reactivate_app(user);
            wait.until(std::time::Duration::from_millis(300), |_| {
                (apps::frontmost_pid_fresh() == Some(user)).then_some(())
            })
            .is_some()
        } else {
            observed_front == Some(user)
        };
        if user_is_front
            && user_focus_needs_restore(
                reactivated,
                self.without_raise,
                user,
                skylight::key_focus_pid,
            )
        {
            skylight::restore_focus_after_without_raise_with_psn(
                user,
                self.prior_key_wid,
                self.pid,
                self.wid,
                self.target_psn,
            );
            return None;
        }
        observed_front.filter(|_| !reactivated)
    }
}

/// Whether the user's window needs the focus record back: when their app was re-activated, or the
/// key focus left it. Posting it while their window is still key re-activates their app, which
/// counts as a disturbance.
fn user_focus_needs_restore(
    reactivated: bool,
    focus_without_raise: bool,
    user: i32,
    key_focus: impl FnOnce() -> Option<i32>,
) -> bool {
    reactivated || (focus_without_raise && key_focus().is_some_and(|pid| pid != user))
}

#[cfg(test)]
mod tests {
    use super::user_focus_needs_restore;

    /// Bench v2: re-posting the focus record to a user window that stayed key
    /// re-activated the user's app after every background pixel click.
    #[test]
    fn user_focus_record_only_when_focus_moved() {
        assert!(!user_focus_needs_restore(false, true, 7, || Some(7)));
        assert!(!user_focus_needs_restore(false, true, 7, || None));
        assert!(user_focus_needs_restore(false, true, 7, || Some(42)));
        let unread = || panic!("the key focus decides nothing here");
        assert!(!user_focus_needs_restore(false, false, 7, unread));
        assert!(user_focus_needs_restore(true, false, 7, unread));
        assert!(user_focus_needs_restore(true, true, 7, unread));
    }

    #[tokio::test]
    async fn run_guarded_always_invalidates_frontmost_pid_cache() {
        let before = crate::apps::frontmost_pid_cache_generation();
        let mut windows = crate::windows::OnScreenWindows::default();
        let (result, _changes) = cua_driver_core::desktop_state::DesktopMode::Foreground
            .scope(async {
                super::run_guarded(None, None, "test.press_key", &mut windows, || Ok(7usize)).await
            })
            .await;
        assert_eq!(result.expect("guarded action ok"), 7);
        let after = crate::apps::frontmost_pid_cache_generation();
        assert!(
            after.wrapping_sub(before) >= 2,
            "run_guarded must unconditionally invalidate frontmost_pid_cache before and after detect"
        );
    }
}

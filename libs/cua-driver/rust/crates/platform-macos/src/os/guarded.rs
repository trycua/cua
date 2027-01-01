// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One background action, and the user's focus around it.

use cua_driver_core::desktop_state::{spawn_blocking, Dispatch, UndoWatch};
use cua_driver_core::os::Refusal;

use super::refuse::windowserver_connection_refusal;
use crate::apps;
use crate::events::{AxSignal, AxWait};
use crate::focus::key_focus::WindowStack;
use crate::input::{skylight, strict_timer};
use crate::key_focus_guard::{stacked, KEY_FOCUS};
use crate::window_change_detector::{
    Changes, Snapshot as WindowChangeSnapshot, WindowChangeDetector,
};
use crate::windows::OnScreenWindows;
use cursor_overlay::{OverlayCommand, OVERLAY};
use std::time::Instant;

/// Separate wall-clock durations for [`run_guarded_with_snapshot`] so
/// post-action window-change detection is never folded into `deliver_ms`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct GuardedTimings {
    pub(super) deliver_ms: u64,
    pub(super) watch_detect_ms: u64,
}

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
    let turn = spawn_blocking(move || {
        let (result, before) = act_guarded(suppressed_pid, prior_front, origin, &mut owned, action);
        (result, before, owned)
    });
    match turn.await {
        Ok((result, before, owned)) => {
            *windows = owned;
            (result, changes_since(before).await)
        }
        Err(error) => {
            crate::windows::invalidate_window_description_cache();
            apps::invalidate_frontmost_pid_cache();
            let error = anyhow::anyhow!("task error: {error}");
            (Err(error), Changes::no_change())
        }
    }
}

/// [`run_guarded`] with a snapshot captured before, evaluating `on_screen`
/// lazily inside the key-focus guard and returning separate delivery and
/// window-change-detection timings.
pub(super) async fn run_guarded_with_snapshot<T: Send + 'static>(
    suppressed_pid: Option<i32>,
    prior_front: Option<i32>,
    origin: &'static str,
    snapshot: WindowChangeSnapshot,
    mut on_screen: OnScreenWindows,
    action: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> (anyhow::Result<T>, Changes, GuardedTimings) {
    let deliver_started = Instant::now();
    let turn = spawn_blocking(move || {
        let initial_snap = cua_driver_core::desktop_state::desktop().snapshot();
        on_screen.clear_if_stale_for_snapshot(initial_snap);
        let guard = suppressed_pid
            .map(|pid| {
                KEY_FOCUS.guard_lazy(pid, prior_front, origin, || {
                    on_screen.clear_if_stale_for_snapshot(
                        cua_driver_core::desktop_state::desktop().snapshot(),
                    );
                    stacked(on_screen.get_or_capture())
                })
            })
            .unwrap_or_default();
        // Seed `front`'s topmost ordinary window ID from the validated snapshot
        // so `guard.finish_with_anchor` runs a targeted above-window query
        // instead of a full-desktop scan while still catching silent raises.
        let front_anchor = prior_front
            .zip(on_screen.as_deref())
            .and_then(|(front, slice)| stacked(slice).top_ordinary_window(front));
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let result = Dispatch::current().check().and_then(|()| action());
        guard.finish_with_anchor(front_anchor);
        result
    });
    let result = turn
        .await
        .unwrap_or_else(|error| Err(anyhow::anyhow!("task error: {error}")));
    let deliver_ms = deliver_started
        .elapsed()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64;
    crate::windows::invalidate_window_description_cache();
    let detect_started = Instant::now();
    let changes = changes_since(snapshot).await;
    let watch_detect_ms = detect_started
        .elapsed()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64;
    apps::invalidate_frontmost_pid_cache();
    (
        result,
        changes,
        GuardedTimings {
            deliver_ms,
            watch_detect_ms,
        },
    )
}

/// The blocking part of [`run_guarded`], for a caller that is off the runtime already. The result
/// comes with the windows from before the action, for [`changes_since`].
pub(super) fn act_guarded<T>(
    suppressed_pid: Option<i32>,
    prior_front: Option<i32>,
    origin: &'static str,
    windows: &mut OnScreenWindows,
    action: impl FnOnce() -> anyhow::Result<T>,
) -> (anyhow::Result<T>, WindowChangeSnapshot) {
    windows.clear_if_stale_for_snapshot(cua_driver_core::desktop_state::desktop().snapshot());
    let before = WindowChangeDetector::snapshot_with_windows(prior_front, windows);
    let stack = windows.as_deref().map(stacked);
    let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
    let result = hold_focus(suppressed_pid, prior_front, origin, stack, action);
    (result, before)
}

/// Run `action` under the key-focus guard. A request that ended while the guard was taken sends
/// nothing. Blocks.
pub(super) fn hold_focus<T>(
    suppressed_pid: Option<i32>,
    prior_front: Option<i32>,
    origin: &'static str,
    stack: Option<WindowStack>,
    action: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let guard = suppressed_pid
        .map(|pid| KEY_FOCUS.guard(pid, prior_front, origin, stack.as_ref()))
        .unwrap_or_default();
    let result = Dispatch::current().check().and_then(|()| action());
    guard.finish();
    result
}

/// What changed since `before`. The action can have moved the front, so a front read earlier no
/// longer counts; the detector reads it anew.
pub(super) async fn changes_since(before: WindowChangeSnapshot) -> Changes {
    crate::windows::invalidate_window_description_cache();
    apps::invalidate_frontmost_pid_cache();
    before.detect_async().await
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
    /// it again. Blocks.
    pub(super) fn enter(
        undo: UndoWatch,
        (pid, wid): (i32, u32),
        prior_front: Option<i32>,
        known: KnownTarget,
        cursor_key: &str,
        on_screen: &mut OnScreenWindows,
    ) -> Result<Self, Refusal> {
        on_screen.clear_if_stale_for_snapshot(cua_driver_core::desktop_state::desktop().snapshot());
        let prior_key_wid = prior_front.filter(|prior| *prior != pid).and_then(|prior| {
            skylight::key_window_of_pid_with_windows(prior, on_screen.as_deref())
        });
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let (without_raise, target_psn) =
            crate::input::mouse::prepare_background_pixel_click_with_focus(
                pid,
                wid,
                known.front,
                known.owner_verified,
                known.focused_window,
            );
        if !without_raise && skylight::windowserver_connection_invalid() {
            return Err(windowserver_connection_refusal(pid, Some(wid)));
        }
        if Dispatch::draw_cursor() && known.pinned_window != Some(wid) {
            OVERLAY.send(cursor_key, OverlayCommand::PinAbove(wid.into()));
        }
        Ok(Self {
            undo,
            pid,
            wid,
            prior_front,
            prior_key_wid,
            target_psn,
            without_raise,
        })
    }

    /// Hand the user's frontmost app and key window back, off the runtime.
    pub(super) async fn restore(self) {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        apps::invalidate_frontmost_pid_cache();
        let _ = spawn_blocking(move || self.restore_blocking()).await;
    }

    /// Hand the user's frontmost app and key window back, by what is observed: the recipe can
    /// report a failure after activating the target, and the input can activate it too. Another app
    /// in front is left alone. Returns the front pid when nothing was changed after reading it.
    pub(super) fn restore_blocking(self) -> Option<i32> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let user = self.prior_front.filter(|user| *user != self.pid)?;
        // The input is only queued, and nothing reports that the target handled it, so an unchanged
        // front does not rule out an activation a moment later. Restoring at the first shift is no
        // better: the prologue causes one, and the target must handle the input while it is active.
        strict_timer::wait(std::time::Duration::from_millis(50));
        apps::invalidate_frontmost_pid_cache();
        if !crate::focus_steal::can_restore(user, self.prior_key_wid) {
            return apps::frontmost_pid_fresh();
        }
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
    async fn a_guarded_action_outdates_the_front_read_before_it() {
        let before = crate::apps::frontmost_pid_cache_generation();
        let mut windows = crate::windows::OnScreenWindows::default();
        let (result, _changes) = cua_driver_core::desktop_state::DesktopMode::Foreground
            .scope(async {
                super::run_guarded(None, None, "test.press_key", &mut windows, || Ok(7usize)).await
            })
            .await;
        assert_eq!(result.expect("guarded action ok"), 7);
        assert_ne!(crate::apps::frontmost_pid_cache_generation(), before);
    }

    #[tokio::test]
    async fn a_guarded_action_that_panics_is_an_error() {
        let mut windows = crate::windows::OnScreenWindows::default();
        let (result, changes) = cua_driver_core::desktop_state::DesktopMode::Foreground
            .scope(async {
                let action = || -> anyhow::Result<()> { panic!("the action failed") };
                super::run_guarded(None, None, "test.press_key", &mut windows, action).await
            })
            .await;
        assert!(result.unwrap_err().to_string().contains("task error"));
        assert!(!changes.needs_restore());
    }

    #[tokio::test]
    async fn run_guarded_with_snapshot_splits_deliver_and_watch_detect_timings() {
        let mut windows = crate::windows::OnScreenWindows::default();
        let snapshot = cua_driver_core::desktop_state::DesktopMode::Foreground
            .scope(async {
                crate::window_change_detector::WindowChangeDetector::snapshot_with_windows(
                    None,
                    &mut windows,
                )
            })
            .await;
        let (result, _changes, timings) = cua_driver_core::desktop_state::DesktopMode::Foreground
            .scope(async {
                super::run_guarded_with_snapshot(
                    None,
                    None,
                    "test.press_key",
                    snapshot,
                    windows,
                    || {
                        std::thread::sleep(std::time::Duration::from_millis(25));
                        Ok(9usize)
                    },
                )
                .await
            })
            .await;
        assert_eq!(result.expect("guarded action ok"), 9);
        assert!(
            timings.deliver_ms >= 20,
            "expected deliver_ms >= 20, got {timings:?}"
        );
    }
}

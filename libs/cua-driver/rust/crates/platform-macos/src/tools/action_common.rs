// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Steps that the macOS action tools share.

use cua_driver_core::desktop_state::{
    desktop, spawn_blocking, DesktopMode, DesktopSnapshot, UndoWatch,
};
use cua_driver_core::pacing::poll_until;
use cua_driver_core::protocol::ToolResult;

use crate::apps;
use crate::input::skylight;
use crate::key_focus_guard::{stacked, KEY_FOCUS};
use crate::window_change_detector::{Changes, WindowChangeDetector};
use crate::windows::OnScreenWindows;

/// The refusal an input error stands for, or `None` for a plain failure.
pub(super) fn input_refusal(error: &anyhow::Error) -> Option<ToolResult> {
    crate::security_prompt::tool_result(error)
        .or_else(|| skylight::foreground_target_tool_result(error))
        .or_else(|| super::key_focus_unconfirmed_error(error))
}

/// Runs one blocking input off the async runtime. An error, a panicked worker
/// included, becomes the result of the tool: its refusal, or "`label` failed".
pub(super) async fn run_input<T: Send + 'static>(
    label: &str,
    input: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, ToolResult> {
    spawn_blocking(input)
        .await
        .unwrap_or_else(|error| Err(anyhow::anyhow!("task error: {error}")))
        .map_err(|error| {
            input_refusal(&error)
                .unwrap_or_else(|| ToolResult::error(format!("{label} failed: {error}")))
        })
}

/// Whether `frontmost_pid_cache` must be cleared after a guarded step.
///
/// Quiet background actions rely on the `NSWorkspace` observer and its safety
/// TTL (plus explicit invalidations on driver-initiated focus mutations). Any
/// action allowed to front its target, any `DesktopState` disconnect, any
/// `focus_epoch` advance, or any observed foreground/window change clears the
/// cache immediately.
fn should_invalidate_frontmost(
    suppressed_pid: Option<i32>,
    foreground_mode: bool,
    before: DesktopSnapshot,
    after: DesktopSnapshot,
    changes: Option<&Changes>,
) -> bool {
    suppressed_pid.is_none()
        || foreground_mode
        || !before.connected
        || !after.connected
        || after.focus_epoch != before.focus_epoch
        || changes.is_some_and(|c| c.needs_restore() || c.earlier_foreground_changed)
}

/// Runs one blocking action while the user's app, `prior_front`, keeps the
/// keyboard, and reports the windows the action changed. `suppressed_pid` is
/// the app whose self-activation is undone, `None` when the action may front
/// it. `windows` is reused when the caller has just captured it.
pub(super) async fn run_guarded<T: Send + 'static>(
    suppressed_pid: Option<i32>,
    prior_front: Option<i32>,
    origin: &'static str,
    windows: &mut OnScreenWindows,
    action: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> (anyhow::Result<T>, Changes) {
    let before = desktop().snapshot();
    let foreground_mode = DesktopMode::foreground();
    let snapshot = WindowChangeDetector::snapshot_with_windows(prior_front, windows);
    let stack = windows.as_deref().map(stacked);
    let result = KEY_FOCUS
        .suppressed(suppressed_pid, prior_front, origin, stack, || {
            spawn_blocking(action)
        })
        .await
        .unwrap_or_else(|error| Err(anyhow::anyhow!("task error: {error}")));
    let after_action = desktop().snapshot();
    if should_invalidate_frontmost(suppressed_pid, foreground_mode, before, after_action, None) {
        apps::invalidate_frontmost_pid_cache();
    }
    let changes = snapshot.detect_async().await;
    let after_detect = desktop().snapshot();
    if should_invalidate_frontmost(
        suppressed_pid,
        foreground_mode,
        after_action,
        after_detect,
        Some(&changes),
    ) {
        apps::invalidate_frontmost_pid_cache();
    }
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

fn should_pin_overlay_after_enter(
    wid: u32,
    already_pinned: Option<u32>,
    draw_cursor: bool,
) -> bool {
    draw_cursor && already_pinned != Some(wid)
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
    /// Remember the user's key window, so the restore hands key status back to
    /// exactly that one, then make the opaque target AppKit-active without
    /// raising or restacking it. Chromium gates and remote-HID proxies such as
    /// iPhone Mirroring require that. The focus record can disturb overlay
    /// ordering, so the agent cursor is pinned above the window again.
    pub(super) async fn enter(
        undo: UndoWatch,
        (pid, wid): (i32, u32),
        prior_front: Option<i32>,
        known: KnownTarget,
        cursor_key: &str,
        on_screen: OnScreenWindows,
    ) -> Result<Self, ToolResult> {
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
            ToolResult::error(format!("Background activation task failed: {error}"))
        })?;
        if !focus.without_raise && skylight::windowserver_connection_invalid() {
            return Err(super::windowserver_connection_refusal(pid, Some(wid)));
        }
        if should_pin_overlay_after_enter(
            wid,
            known.pinned_window,
            cua_driver_core::desktop_state::Dispatch::draw_cursor(),
        ) {
            crate::cursor::overlay::send_command(
                cursor_key.to_owned(),
                cursor_overlay::OverlayCommand::PinAbove(wid.into()),
            );
        }
        Ok(focus)
    }

    /// Hand the user's frontmost app and key window back, off the runtime.
    pub(super) async fn restore(self) {
        apps::invalidate_frontmost_pid_cache();
        let _ = spawn_blocking(move || self.restore_blocking()).await;
    }

    /// Hand the user's frontmost app and key window back.
    ///
    /// The no-raise record can make NSWorkspace report the target as active
    /// even though its window never moved in z-order. Once the input has been
    /// queued, restore the prior app if the target is still reported
    /// frontmost. Base this on observed state, not `without_raise`: the private
    /// recipe can report failure after partially activating the target, and the
    /// raw input can self-activate even when that recipe is unavailable. Do not
    /// overwrite a different app here; the wildcard suppression lease handles
    /// genuine side effects.
    ///
    /// Returns the freshly observed frontmost pid only when no focus mutation
    /// was performed after reading it, so an immediately following `OrderWatch`
    /// finish can skip repeating `_SLPSGetFrontProcess`.
    pub(super) fn restore_blocking(self) -> Option<i32> {
        let user = self.prior_front.filter(|user| *user != self.pid)?;
        std::thread::sleep(std::time::Duration::from_millis(50));
        apps::invalidate_frontmost_pid_cache();
        let observed_front = apps::frontmost_pid_fresh();
        let reactivated = observed_front == Some(self.pid)
            && self
                .undo
                .may_undo(crate::hid_activity::user_switched_recently);
        let user_is_front = if reactivated {
            let _ = apps::reactivate_app(user);
            let ms = std::time::Duration::from_millis;
            poll_until(ms(300), ms(15), || {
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

/// Whether the user's window needs the focus record back after a background
/// pixel action.
///
/// The prologue leaves the user's window key, but the input can still make the
/// target self-activate, and re-activating the prior app does not by itself make
/// its window key again. So it does when their app was re-activated, or when
/// WindowServer's key focus left it. Posting the record while their window is
/// still key re-activates their app (AppKit sends it didBecomeActive), which
/// Bench v2 counted as a disturbance after every background pixel click.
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
    use super::{
        should_invalidate_frontmost, should_pin_overlay_after_enter, user_focus_needs_restore,
    };
    use crate::window_change_detector::{Changes, WindowEvent};
    use cua_driver_core::desktop_state::DesktopSnapshot;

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

    #[test]
    fn background_focus_enter_skips_redundant_pin_for_same_window() {
        assert!(!should_pin_overlay_after_enter(42, Some(42), true));
        assert!(!should_pin_overlay_after_enter(42, None, false));
        assert!(!should_pin_overlay_after_enter(42, Some(7), false));
        assert!(should_pin_overlay_after_enter(42, None, true));
        assert!(should_pin_overlay_after_enter(42, Some(7), true));
    }

    #[test]
    fn guarded_action_invalidates_frontmost_only_when_focus_may_have_moved() {
        let snap = |connected, focus_epoch| DesktopSnapshot {
            connected,
            focus_epoch,
            ..DesktopSnapshot::default()
        };
        let quiet = snap(true, 10);
        let no_change = Changes::no_change();
        let deferred = Changes::deferred();

        // Quiet connected background steps keep the cached frontmost pid.
        assert!(!should_invalidate_frontmost(
            Some(42),
            false,
            quiet,
            quiet,
            None
        ));
        assert!(!should_invalidate_frontmost(
            Some(42),
            false,
            quiet,
            quiet,
            Some(&no_change)
        ));
        assert!(!should_invalidate_frontmost(
            Some(42),
            false,
            quiet,
            quiet,
            Some(&deferred)
        ));

        // Actions allowed to front, foreground mode, disconnects, and epoch changes invalidate.
        assert!(should_invalidate_frontmost(
            None,
            false,
            quiet,
            quiet,
            Some(&no_change)
        ));
        assert!(should_invalidate_frontmost(
            Some(42),
            true,
            quiet,
            quiet,
            Some(&no_change)
        ));
        assert!(should_invalidate_frontmost(
            Some(42),
            false,
            snap(false, 10),
            quiet,
            Some(&no_change)
        ));
        assert!(should_invalidate_frontmost(
            Some(42),
            false,
            quiet,
            snap(false, 10),
            Some(&no_change)
        ));
        assert!(should_invalidate_frontmost(
            Some(42),
            false,
            quiet,
            snap(true, 11),
            Some(&no_change)
        ));

        // Observed foreground or window changes invalidate.
        let fg_changed = Changes {
            foreground_changed: true,
            ..Changes::no_change()
        };
        assert!(should_invalidate_frontmost(
            Some(42),
            false,
            quiet,
            quiet,
            Some(&fg_changed)
        ));

        let earlier_fg = Changes {
            earlier_foreground_changed: true,
            ..Changes::no_change()
        };
        assert!(should_invalidate_frontmost(
            Some(42),
            false,
            quiet,
            quiet,
            Some(&earlier_fg)
        ));

        let new_window = Changes {
            new_windows: vec![WindowEvent {
                window_id: 7,
                pid: 42,
                app_name: "App".to_owned(),
                title: "Dialog".to_owned(),
            }],
            ..Changes::no_change()
        };
        assert!(should_invalidate_frontmost(
            Some(42),
            false,
            quiet,
            quiet,
            Some(&new_window)
        ));
    }
}

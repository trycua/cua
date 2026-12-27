// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Binds Linux windows to the shared foreground transaction
//! ([`cua_driver_core::desktop_state::foreground`]): which compositor adapter
//! owns a target, and what each action gives focus back to there. Wayland
//! adapters supply mechanical save, focus and restore steps; X11 supplies
//! activate and report steps.

use std::cell::Cell;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;

use crate::desktop::{Compositor, Desktop};
use crate::input::focus_guard::{self, FocusSnapshot};
use crate::input::foreground::{self as x11, Activated};
use crate::input::handback::{popup_after, Borrowed};
use crate::input::{ForegroundOptions, ForegroundReport, Request};
use crate::wayland::PointerButton;
use cua_driver_core::desktop_state::foreground;
use cua_driver_core::desktop_state::{DesktopMode, Window, Worker};
use cua_driver_core::os_backend::with_foreground;
use cua_driver_core::screen_lock::{admit, LockScope};
use cua_driver_core::tool::DesktopLease;

pub mod lock_probe;

/// Refuse an operation of `scope` the session lock does not admit.
/// `focused` is the target's exact focus, read back right before dispatch;
/// `None` when the operation needs none or it could not be read.
pub fn admit_lock(scope: LockScope, focused: Option<bool>) -> Result<()> {
    if !scope.needs_probe() {
        return Ok(());
    }
    admit(scope, &lock_probe::locked(), focused)
}

/// Whether a foreground transaction gives focus back once its body ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreMode {
    RestorePrevious,
    /// The target is focused and confirmed as for `RestorePrevious`, and keeps
    /// the focus once the body succeeded. A failed body gives it back.
    KeepFocused,
    /// The body activates the target itself and leaves it focused.
    LeaveFocused,
}

/// What each kind of foreground action does with the focus it took.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ForegroundPolicy {
    /// `type_text`.
    pub typing: RestoreMode,
    /// `press_key` with or without modifiers.
    pub key: RestoreMode,
    /// `click` with the left or middle button.
    pub click: RestoreMode,
    /// `click` with the right button, which opens a context menu that giving
    /// focus back would close. The X11 restore detects that menu and keeps the
    /// target focused. A Wayland client cannot see another client's popups, so
    /// there the button decides.
    pub context_click: RestoreMode,
    /// Double clicks, `scroll` and `drag`.
    pub gesture: RestoreMode,
    /// `invoke_menu` and `set_value`, whose action opens a menu or popup that
    /// giving focus back would close, as for `context_click`.
    pub menu: RestoreMode,
    /// The browser setup and consent flows, which act for the driver rather
    /// than the agent.
    pub setup: RestoreMode,
}

impl ForegroundPolicy {
    /// What a click of the X11-numbered `button` does with the focus it took.
    pub fn click_of(self, button: u8) -> RestoreMode {
        match PointerButton::from(button) {
            PointerButton::Right => self.context_click,
            PointerButton::Left | PointerButton::Middle => self.click,
        }
    }
}

/// The one table of foreground restore rules. XWayland takes the X11 input
/// routes, so it reads the X11 row. Pass a niri claim through
/// [`Desktop::attested`] first.
pub fn foreground_policy(desktop: Desktop) -> ForegroundPolicy {
    use RestoreMode::{KeepFocused as Keep, LeaveFocused as Leave, RestorePrevious as Restore};
    // X11 detects popups at restore. Wayland leaves them focused. Only niri
    // can also give focus back after native Wayland gestures.
    let native = matches!(desktop, Desktop::Wayland(_));
    ForegroundPolicy {
        typing: Restore,
        key: Restore,
        click: Restore,
        context_click: if native { Keep } else { Restore },
        gesture: if native && desktop != Desktop::Wayland(Compositor::Niri) {
            Leave
        } else {
            Restore
        },
        menu: if native { Leave } else { Restore },
        setup: Restore,
    }
}

/// This session's [`foreground_policy`].
pub fn session_policy() -> ForegroundPolicy {
    foreground_policy(crate::desktop::desktop().attested())
}

/// Run `body` with the exact `pid`/`window_id` pair focused. On Wayland a
/// compositor adapter confirms the pair and restores the prior focus
/// afterwards; on a generic wlroots compositor without a dedicated IPC
/// adapter, `zwlr_foreign_toplevel_manager_v1` activates and confirms the
/// verified toplevel on one live connection and restores any prior active
/// toplevel afterwards. Global input is refused when no adapter can confirm
/// it. On X11 [`with_x11_foreground`] activates the window and restores the
/// prior focus afterwards. [`RestoreMode::KeepFocused`] skips that restore once
/// `body` succeeded. [`RestoreMode::LeaveFocused`] runs `body` as it is: it
/// activates the target itself and leaves it focused.
pub fn with_target_foreground<T>(
    req: Request<'_>,
    pid: u32,
    window_id: u64,
    mode: RestoreMode,
    body: impl FnOnce(Request<'_>) -> Result<T>,
) -> Result<T> {
    let req = Request {
        target: Some(Window { pid, id: window_id }),
        keep_focus: mode == RestoreMode::KeepFocused,
        ..req
    };
    if let RestoreMode::LeaveFocused = mode {
        // The body activates the target itself.
        admit_lock(LockScope::TargetBoundInput, None)?;
        return body(req);
    }
    if crate::desktop::desktop() == Desktop::X11 {
        return with_x11_foreground(req, window_id, ForegroundOptions::pointer(), mode, body)
            .map(|(value, _report)| value);
    }
    // Checked again once the target has focus.
    admit_lock(LockScope::TargetBoundInput, None)?;
    let target = Window { pid, id: window_id };
    crate::wayland::compositor::with_focus(req, target, |req| {
        if LockScope::WindowInput.needs_probe() {
            let focused = crate::wayland::compositor::holds_keyboard(window_id);
            admit_lock(LockScope::WindowInput, focused)?;
        }
        body(req)
    })
}

/// The X11 foreground transaction (`delivery_mode:"foreground"`): activate
/// `xid` and read back that it holds the active window and input focus,
/// admit the lock for window input, run `body`, then report where focus and
/// the target process's windows ended up. [`RestoreMode::RestorePrevious`]
/// then gives the focus back to the window that held it before, even when
/// activation or the body failed, since focus may have moved either way,
/// unless the body opened a menu: the target then keeps the focus and the
/// report names the menu ([`ForegroundReport::menu_open`]).
/// The other modes leave the target active.
pub fn with_x11_foreground<T>(
    req: Request<'_>,
    xid: u64,
    opts: ForegroundOptions,
    mode: RestoreMode,
    body: impl FnOnce(Request<'_>) -> Result<T>,
) -> Result<(T, ForegroundReport)> {
    with_foreground(
        || X11Front::acquire(req, xid, opts, mode),
        |front| {
            let req = Request {
                transaction: front.lease.as_ref().or(req.transaction),
                ..req
            };
            let value = front.worker.run(|| body(req))?;
            let mut report = front.activated.report(req);
            if let Some(saved) = &front.saved {
                report.menu_open = popup_after(&**saved, front.target);
            }
            Ok((value, report))
        },
    )
}

/// An X11 window that holds the active window and the input focus. Dropping it
/// gives the focus back, then lets the next transaction in.
struct X11Front {
    activated: Activated,
    saved: Option<Arc<FocusSnapshot>>,
    worker: Worker,
    lease: Option<DesktopLease>,
    target: Window,
}

impl X11Front {
    fn acquire(
        req: Request<'_>,
        xid: u64,
        opts: ForegroundOptions,
        mode: RestoreMode,
    ) -> Result<Self> {
        if DesktopMode::foreground() {
            let worker = Worker::direct()?;
            let activated = x11::activate(req, xid, opts, true)?;
            activated.validate(&worker)?;
            return Ok(Self {
                activated,
                saved: None,
                worker,
                lease: None,
                target: Window { pid: 0, id: xid },
            });
        }
        let lease = (mode == RestoreMode::RestorePrevious)
            .then(|| hold_transaction(req))
            .transpose()?;
        let req = Request {
            transaction: lease.as_ref().or(req.transaction),
            ..req
        };
        // Checked again once the target is confirmed active.
        admit_lock(LockScope::TargetBoundInput, None)?;
        let target_pid = crate::x11::window_pid(xid).or(opts.target_pid);
        let Borrowed {
            worker,
            saved,
            may_activate,
        } = focus_guard::borrow(xid, target_pid, mode)?;
        let activated = x11::activate(req, xid, opts, may_activate);
        // A revoked loan has no remaining probe budget. Surface its reason even
        // when activation itself timed out or a notification races the probe.
        worker.check()?;
        let activated = activated?;
        // Re-check after activation (in case the screen locked while waiting for
        // focus). `LockState::Unknown` (an owned screensaver or live probe failed)
        // still refuses even though `activate` confirmed X11 focus, while
        // `LockState::Unavailable` (headless Xvfb) requires this confirmed focus.
        let admission = admit_lock(LockScope::WindowInput, Some(true));
        worker.check()?;
        admission?;
        activated.validate(&worker)?;
        Ok(Self {
            activated,
            saved,
            worker,
            lease,
            target: Window {
                pid: target_pid.unwrap_or_default(),
                id: xid,
            },
        })
    }
}

/// [`foreground::transaction`] for a Linux input request: it holds the desktop
/// lane for the request's action, and the body's own requests borrow it. When
/// the request keeps the focus, a body that succeeded skips `restore`.
pub(crate) fn transaction<A, S, T>(
    req: Request<'_>,
    adapter: &mut A,
    save: impl FnOnce(&mut A) -> Result<Option<S>>,
    focus: impl FnOnce(&mut A, Option<&S>) -> Result<()>,
    body: impl FnOnce(Request<'_>) -> Result<T>,
    restore: impl FnOnce(&mut A, S, Instant) -> Result<()>,
) -> Result<T> {
    let kept = Cell::new(false);
    foreground::transaction(
        || hold_transaction(req),
        adapter,
        save,
        focus,
        |lease| {
            let value = body(Request {
                transaction: lease.or(req.transaction),
                keep_focus: false,
                ..req
            })?;
            kept.set(req.keep_focus);
            Ok(value)
        },
        |adapter, saved, cleanup| {
            if kept.get() {
                return Ok(());
            }
            restore(adapter, saved, cleanup)
        },
    )
}

fn hold_transaction(req: Request<'_>) -> Result<DesktopLease> {
    foreground::hold(req.transaction, || {
        req.admit(|| ())?;
        req.pause(foreground::POLL);
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::action::Action;
    use std::time::Duration;

    #[test]
    fn the_operation_deadline_never_passes_the_bound_action() {
        let unbound = foreground::operation_deadline(Duration::from_secs(5));
        assert!(unbound > Instant::now() + Duration::from_secs(4));
        let action = Action::new(Duration::from_millis(20));
        assert!(Request::new(&action).deadline(Duration::from_secs(5)) <= action.deadline());
    }

    #[test]
    fn a_native_wayland_right_click_keeps_the_focus_other_clicks_give_back() {
        let compositors = [
            Compositor::Injected,
            Compositor::Hyprland,
            Compositor::Niri,
            Compositor::Other,
        ];
        let (left, middle, right) = (1, 2, 3);
        for compositor in compositors {
            let native = foreground_policy(Desktop::Wayland(compositor));
            assert_eq!(native.click_of(right), RestoreMode::KeepFocused);
            for desktop in [Desktop::XWayland(compositor), Desktop::X11] {
                // The X11 restore looks for the menu itself.
                let x11 = foreground_policy(desktop);
                assert_eq!(x11.click_of(right), RestoreMode::RestorePrevious);
            }
            for button in [left, middle] {
                assert_eq!(native.click_of(button), RestoreMode::RestorePrevious);
            }
        }
    }

    #[test]
    fn a_kept_focus_is_given_back_only_when_the_body_failed() {
        let run = |keep_focus, fails: bool| {
            let mut events = Vec::new();
            let sent = transaction(
                Request {
                    keep_focus,
                    ..Request::default()
                },
                &mut events,
                |_| Ok(Some("prior")),
                |events, _| {
                    events.push("focus");
                    Ok(())
                },
                |req| {
                    // A nested confirmation decides for itself.
                    assert!(!req.keep_focus);
                    anyhow::ensure!(!fails, "the press was refused");
                    Ok(())
                },
                |events, _, _| {
                    events.push("restore");
                    Ok(())
                },
            );
            assert_eq!(sent.is_err(), fails);
            events
        };
        assert_eq!(run(true, false), ["focus"]);
        assert_eq!(run(true, true), ["focus", "restore"]);
        assert_eq!(run(false, false), ["focus", "restore"]);
    }

    #[test]
    fn x11_restores_every_action_and_wayland_all_but_menus_and_gestures_off_niri() {
        let compositors = [
            Compositor::Injected,
            Compositor::Hyprland,
            Compositor::Niri,
            Compositor::Other,
        ];
        let x11 = std::iter::once(Desktop::X11).chain(compositors.map(Desktop::XWayland));
        for desktop in x11 {
            let policy = foreground_policy(desktop);
            let modes = [
                policy.typing,
                policy.key,
                policy.click,
                policy.context_click,
                policy.gesture,
                policy.menu,
                policy.setup,
            ];
            for mode in modes {
                assert_eq!(mode, RestoreMode::RestorePrevious, "{desktop:?}");
            }
        }
        for desktop in compositors.map(Desktop::Wayland) {
            let policy = foreground_policy(desktop);
            for restored in [policy.typing, policy.key, policy.click, policy.setup] {
                assert_eq!(restored, RestoreMode::RestorePrevious, "{desktop:?}");
            }
            assert_eq!(policy.menu, RestoreMode::LeaveFocused, "{desktop:?}");
            let gesture = if desktop == Desktop::Wayland(Compositor::Niri) {
                RestoreMode::RestorePrevious
            } else {
                RestoreMode::LeaveFocused
            };
            assert_eq!(policy.gesture, gesture, "{desktop:?}");
        }
    }

    #[test]
    fn leave_focused_runs_the_body_without_a_compositor_transaction() {
        let ran =
            with_target_foreground(Request::default(), 1, 2, RestoreMode::LeaveFocused, |_| {
                Ok("sent")
            });
        assert_eq!(ran.unwrap(), "sent");
    }

    #[test]
    fn nested_focus_confirmation_reuses_the_outer_lease() {
        let sent = transaction(
            Request::default(),
            &mut (),
            |()| Ok(Some("prior")),
            |(), _| Ok(()),
            |outer| {
                let action = Action::new(Duration::from_millis(200));
                let req = Request {
                    action: Some(&action),
                    ..outer
                };
                transaction(
                    req,
                    &mut (),
                    |()| Ok(Some("prior")),
                    |(), _| Ok(()),
                    |_| Ok("click sent"),
                    |(), _, _| Ok(()),
                )
            },
            |(), _, _| Ok(()),
        );
        assert_eq!(sent.unwrap(), "click sent");
    }

    #[test]
    fn transaction_with_wlr_plan_activates_dispatches_and_restores_or_refuses() {
        use crate::wlr_foreign_toplevel::{
            check_activation, plan_restore, plan_save, ActivationState, LiveToplevel, RestorePlan,
            SavePlan,
        };
        let browser = 0xff00_0000_u32;
        let term = 0xff00_0001_u32;
        let make = |b_act, t_act| {
            vec![
                LiveToplevel {
                    protocol_id: browser,
                    title: "New Tab".into(),
                    app_id: "chromium".into(),
                    activated: b_act,
                    closed: false,
                },
                LiveToplevel {
                    protocol_id: term,
                    title: "foot".into(),
                    app_id: "foot".into(),
                    activated: t_act,
                    closed: false,
                },
            ]
        };

        // type_text: unfocused target activates, runs body once, restores prior.
        let mut typed = false;
        let mut state = (make(false, true), Vec::new());
        let outcome = transaction(
            Request::default(),
            &mut state,
            |(s, _)| match plan_save(browser, s).unwrap() {
                SavePlan::AlreadyFocused => Ok(None),
                SavePlan::NeedsActivation { prior } => Ok(Some(prior)),
            },
            |(s, events), _| {
                events.push(("activate", browser));
                s[0].activated = true;
                s[1].activated = false;
                anyhow::ensure!(
                    check_activation(browser, s) == ActivationState::Confirmed,
                    "foreground_unavailable: not activated"
                );
                Ok(())
            },
            |_| {
                typed = true;
                Ok("typed")
            },
            |(s, events), prior, _| {
                if let RestorePlan::Activate(id) = plan_restore(browser, prior, s) {
                    events.push(("restore", id));
                }
                Ok(())
            },
        );
        assert_eq!(outcome.unwrap(), "typed");
        assert!(typed);
        assert_eq!(state.1, vec![("activate", browser), ("restore", term)]);

        // press_key: failed activation (wrong window stays active) never invokes body.
        let mut pressed = false;
        let mut stuck = make(false, true);
        let err = transaction(
            Request::default(),
            &mut stuck,
            |s| match plan_save(browser, s).unwrap() {
                SavePlan::AlreadyFocused => Ok(None),
                SavePlan::NeedsActivation { prior } => Ok(Some(prior)),
            },
            |s, _| {
                anyhow::ensure!(
                    check_activation(browser, s) == ActivationState::Confirmed,
                    "foreground_unavailable: compositor kept wrong window active; no input was sent"
                );
                Ok(())
            },
            |_| {
                pressed = true;
                Ok("pressed")
            },
            |_, _, _| Ok(()),
        )
        .unwrap_err()
        .to_string();
        assert!(!pressed);
        assert!(err.starts_with("foreground_unavailable:"));

        // Restore failure after press_key ran reports that input was sent.
        let mut pressed_once = false;
        let mut after_ok = make(false, true);
        let err = transaction(
            Request::default(),
            &mut after_ok,
            |s| match plan_save(browser, s).unwrap() {
                SavePlan::AlreadyFocused => Ok(None),
                SavePlan::NeedsActivation { prior } => Ok(Some(prior)),
            },
            |s, _| {
                s[0].activated = true;
                s[1].activated = false;
                Ok(())
            },
            |_| {
                pressed_once = true;
                Ok("pressed")
            },
            |_, _, _| anyhow::bail!("prior toplevel timed out"),
        )
        .unwrap_err();
        assert!(pressed_once);
        assert!(err
            .to_string()
            .contains("the input was sent, but the prior focus could not be restored"));
    }
}

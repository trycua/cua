// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Binds Linux windows to the shared foreground transaction
//! ([`cua_driver_core::desktop_state::foreground`]): which compositor adapter
//! owns a target, and what each action gives focus back to there. Wayland
//! adapters supply mechanical save, focus and restore steps; X11 supplies
//! activate and report steps.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::desktop::{Compositor, Desktop};
use crate::input::{ForegroundOptions, ForegroundReport, Request};
use cua_driver_core::desktop_state::foreground::{self, identity};
use cua_driver_core::desktop_state::{DesktopMode, Window};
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
    /// `click`.
    pub click: RestoreMode,
    /// Double clicks, `scroll` and `drag`.
    pub gesture: RestoreMode,
    /// Right clicks and `set_value`, whose input opens a menu or popup that
    /// giving focus back would close. The X11 restore detects that popup and
    /// keeps the target focused; the Wayland adapters cannot.
    pub menu: RestoreMode,
    /// The browser setup and consent flows, which act for the driver rather
    /// than the agent.
    pub setup: RestoreMode,
}

/// The one table of foreground restore rules. XWayland takes the X11 input
/// routes, so it reads the X11 row. Pass a niri claim through
/// [`Desktop::attested`] first.
pub fn foreground_policy(desktop: Desktop) -> ForegroundPolicy {
    use RestoreMode::{LeaveFocused as Leave, RestorePrevious as Restore};
    // X11 detects popups at restore. Wayland leaves them focused. Only niri
    // can also give focus back after native Wayland gestures.
    let native = matches!(desktop, Desktop::Wayland(_));
    ForegroundPolicy {
        typing: Restore,
        key: Restore,
        click: Restore,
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
/// prior focus afterwards. [`RestoreMode::LeaveFocused`] runs `body` as it is:
/// it activates the target itself and leaves it focused.
pub fn with_target_foreground<T>(
    req: Request<'_>,
    pid: u32,
    window_id: u64,
    mode: RestoreMode,
    body: impl FnOnce(Request<'_>) -> Result<T>,
) -> Result<T> {
    use crate::wayland::{kwin_helper, niri, shell_helper, sway_ipc, umbriel_ipc};
    let req = Request {
        target: Some(Window { pid, id: window_id }),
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
    let body = |req: Request<'_>| {
        if !LockScope::WindowInput.needs_probe() {
            return body(req);
        }
        let focused = if niri::is_session() {
            let focused = niri::keyboard_focus().ok();
            focused.map(|focused| focused == Some(window_id))
        } else {
            Some(true)
        };
        admit_lock(LockScope::WindowInput, focused)?;
        body(req)
    };
    let confirm = || req.deadline(FOCUS_CONFIRM_CAP);
    if niri::is_session() {
        return transaction(
            req,
            &mut niri::ipc().for_input(req),
            |ipc| niri::save_focus(ipc, pid, window_id),
            |ipc, saved| match saved {
                Some(saved) => niri::focus_saved(ipc, saved, niri::FOCUS_CONFIRM_TIMEOUT),
                None => niri::activate(req, window_id, Some(pid)),
            },
            body,
            niri::restore_saved,
        );
    }
    let sway_windows = sway_ipc::list_windows_checked();
    let tree_target = |windows: &[crate::wayland::window_tree::Window]| {
        windows
            .iter()
            .find(|w| w.id == window_id)
            .map(|w| (w.pid, w.id))
    };
    let target = (pid, window_id);
    if let Ok(Some(windows)) = &sway_windows {
        if let Some(seen) = tree_target(windows) {
            identity(&target, Some(&seen))?;
            return with_ipc_focus(req, target, sway_ipc::focused, sway_ipc::focus, body);
        }
    }
    let umbriel_session = umbriel_ipc::is_session();
    if let Some(seen) = umbriel_ipc::list_windows().as_deref().and_then(tree_target) {
        identity(&target, Some(&seen))?;
        return with_ipc_focus(req, target, umbriel_ipc::focused, umbriel_ipc::focus, body);
    }
    if crate::wayland::is_kwin_window(window_id) {
        use crate::wayland::{kwin_capture, kwin_gate};
        crate::wayland::refuse_kwin_input(window_id)?;
        // Activation runs inside the input gate, so focus confirmed for the
        // target stays bound to it: input that would reach another window if
        // focus moves again is held back and fails the call.
        return transaction(
            req,
            &mut (),
            |()| {
                let owner_id = kwin_capture::popup_owner(window_id)
                    .and_then(|uuid| kwin_capture::known_id_for(&uuid));
                Ok(Some(kwin_restore_target(
                    window_id,
                    kwin_gate::active_window()?,
                    owner_id,
                )))
            },
            |(), _| Ok(()),
            |req| {
                kwin_gate::gated(req, window_id, |req| {
                    kwin_gate::activate_for_input(req, window_id, Some(pid))?;
                    body(req)
                })
            },
            |(), prior, _cleanup| prior.map_or(Ok(()), |prior| kwin_capture::activate(prior, None)),
        );
    }
    let kwin_windows = kwin_helper::list_windows();
    if kwin_windows.as_ref().is_some_and(|windows| {
        windows
            .iter()
            .any(|window| window.pid == pid && window.token == window_id)
    }) {
        // A helper token has no activation route; KWin input goes through the
        // window handles of the KWin capture adapter above.
        return Err(append_kwin_registration_hint(
            anyhow::anyhow!(
                "foreground_unavailable: the target window is verified, but this compositor offers only focus-bound input; refusing raw input until a target-bound input path exists"
            ),
            true,
        ));
    }
    let shell_windows = shell_helper::trusted_window_ids_for_pid(pid);
    if shell_windows
        .as_ref()
        .is_some_and(|ids| ids.iter().filter(|&&id| id == window_id).count() == 1)
    {
        return with_ipc_focus(
            req,
            target,
            |deadline| {
                let prior = shell_helper::trusted_focus(deadline)?;
                prior
                    .and_then(|(pid, id)| pid.map(|pid| (pid, id)))
                    .map(Some)
                    .context("foreground_unavailable: the compositor exposes no restorable prior focus, so nothing was focused")
            },
            shell_helper::trusted_focus_window,
            body,
        );
    }
    let adapters = crate::wlr_foreign_toplevel::DedicatedAdapters {
        wayland: crate::wayland::is_wayland(),
        niri: false,
        sway: !matches!(sway_windows, Ok(None)),
        umbriel: umbriel_session,
        hyprland: crate::wayland::hyprland::is_session(),
        kwin: kwin_windows.is_some() || crate::wayland::kwin_capture::is_confirmed_session(),
        gnome_shell: shell_windows.is_some(),
        injected: crate::wayland::is_inject_mode(),
    };
    let wlr_session = if crate::wlr_foreign_toplevel::allow_generic_wlroots(adapters) {
        crate::wayland::ForeignToplevelSession::open(pid, window_id, confirm())?
    } else {
        None
    };
    if let Some(mut session) = wlr_session {
        return transaction(
            req,
            &mut session,
            |session| match session.save(confirm())? {
                crate::wlr_foreign_toplevel::SavePlan::AlreadyFocused => Ok(None),
                crate::wlr_foreign_toplevel::SavePlan::NeedsActivation { prior } => Ok(Some(prior)),
            },
            |session, _| session.focus(confirm()),
            body,
            |session, prior, cleanup| session.restore(prior, cleanup),
        );
    }
    Err(append_kwin_registration_hint(
        anyhow::anyhow!(
            "foreground_unavailable: no trusted Wayland compositor adapter can confirm exact target window {window_id} for pid {pid}; no global keyboard input was sent"
        ),
        crate::wayland::kwin_capture::is_confirmed_session(),
    ))
}

/// Sway, Umbriel and the Shell helper all expose a restorable (PID, window ID).
/// GNOME refuses a missing prior, while the tree adapters can start unfocused.
fn with_ipc_focus<T>(
    req: Request<'_>,
    target: (u32, u64),
    read: impl FnOnce(Instant) -> Result<Option<(u32, u64)>>,
    focus: fn(u32, u64, Instant) -> Result<()>,
    body: impl FnOnce(Request<'_>) -> Result<T>,
) -> Result<T> {
    transaction(
        req,
        &mut (),
        |()| {
            let prior = read(req.deadline(FOCUS_CONFIRM_CAP))?;
            Ok((prior != Some(target)).then_some(prior))
        },
        |(), _| focus(target.0, target.1, req.deadline(FOCUS_CONFIRM_CAP)),
        body,
        |(), prior, cleanup| prior.map_or(Ok(()), |(pid, id)| focus(pid, id, cleanup)),
    )
}

fn append_kwin_registration_hint(error: anyhow::Error, confirmed_kwin: bool) -> anyhow::Error {
    let hint = confirmed_kwin
        .then(crate::wayland::kwin_access::input_refusal_hint)
        .flatten();
    match hint {
        Some(hint) => anyhow::anyhow!(
            "{}",
            crate::kwin_registration::append_hint(&error.to_string(), Some(&hint))
        ),
        None => error,
    }
}

/// Which previously active KWin window to re-activate after an action on
/// `window_id`. Re-activating `window_id` itself is a no-op, and re-activating
/// a popup's verified owning top-level can dismiss a submenu or steal focus
/// from a dialog opened by the action.
fn kwin_restore_target(
    window_id: u64,
    prior: Option<u64>,
    popup_owner: Option<u64>,
) -> Option<u64> {
    prior.filter(|prior| *prior != window_id && Some(*prior) != popup_owner)
}

/// The X11 foreground transaction (`delivery_mode:"foreground"`): activate
/// `xid` and read back that it holds the active window and input focus,
/// admit the lock for window input, run `body`, then report where focus and
/// the target process's windows ended up. [`RestoreMode::RestorePrevious`]
/// then gives the focus back to the window that held it before, even when
/// activation or the body failed, since focus may have moved either way,
/// unless the body opened a menu: the target then keeps the focus and the
/// report names the menu ([`ForegroundReport::menu_open`]).
/// [`RestoreMode::LeaveFocused`] leaves the target active.
pub fn with_x11_foreground<T>(
    req: Request<'_>,
    xid: u64,
    opts: ForegroundOptions,
    mode: RestoreMode,
    body: impl FnOnce(Request<'_>) -> Result<T>,
) -> Result<(T, ForegroundReport)> {
    use crate::input::{focus_guard, foreground as x11};
    use cua_driver_core::desktop_state::handback::{popup_after, Borrowed};
    use cua_driver_core::desktop_state::Worker;
    if DesktopMode::foreground() {
        let worker = Worker::direct()?;
        let activated = x11::activate(req, xid, opts, true)?;
        activated.validate(&worker)?;
        return Ok((worker.run(|| body(req))?, activated.report(req)));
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
    let value = worker.run(|| body(req))?;
    let mut report = activated.report(req);
    if let Some(saved) = saved {
        let target = Window {
            pid: target_pid.unwrap_or_default(),
            id: xid,
        };
        report.menu_open = popup_after(&*saved, target);
    }
    Ok((value, report))
}

/// How long a compositor may take to apply and report a focus change.
const FOCUS_CONFIRM_CAP: Duration = Duration::from_millis(500);

/// [`foreground::transaction`] for a Linux input request: it holds the desktop
/// lane for the request's action, and the body's own requests borrow it.
pub(crate) fn transaction<A, S, T>(
    req: Request<'_>,
    adapter: &mut A,
    save: impl FnOnce(&mut A) -> Result<Option<S>>,
    focus: impl FnOnce(&mut A, Option<&S>) -> Result<()>,
    body: impl FnOnce(Request<'_>) -> Result<T>,
    restore: impl FnOnce(&mut A, S, Instant) -> Result<()>,
) -> Result<T> {
    foreground::transaction(
        || hold_transaction(req),
        adapter,
        save,
        focus,
        |lease| {
            body(Request {
                transaction: lease.or(req.transaction),
                ..req
            })
        },
        restore,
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

    #[test]
    fn the_operation_deadline_never_passes_the_bound_action() {
        let unbound = foreground::operation_deadline(Duration::from_secs(5));
        assert!(unbound > Instant::now() + Duration::from_secs(4));
        let action = Action::new(Duration::from_millis(20));
        assert!(Request::new(&action).deadline(Duration::from_secs(5)) <= action.deadline());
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
    fn kwin_restore_skips_the_target_and_a_popups_verified_owner() {
        assert_eq!(kwin_restore_target(10, Some(10), None), None);
        assert_eq!(kwin_restore_target(10, Some(20), None), Some(20));
        assert_eq!(kwin_restore_target(10, Some(20), Some(20)), None);
        assert_eq!(kwin_restore_target(10, Some(30), Some(20)), Some(30));
        assert_eq!(kwin_restore_target(10, None, Some(20)), None);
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

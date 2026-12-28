// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The foreground on Linux: which compositor adapter owns a target, what each
//! action gives the focus back to, and the one guard that holds it meanwhile.

use std::cell::{Cell, RefCell};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::desktop::{Compositor, Desktop};
use crate::input::action::Action;
use crate::input::focus_guard::{self, FocusSnapshot};
use crate::input::focus_report::with_foreground_report;
use crate::input::foreground::{self as x11, Activated};
use crate::input::handback::{popup_after, Borrowed};
use crate::input::{ForegroundOptions, Request};
use crate::wayland::{compositor, gate, PointerButton};
use cua_driver_core::desktop_state::foreground::{hold, CLEANUP_CAP, POLL};
use cua_driver_core::desktop_state::{DesktopMode, Window, Worker};
use cua_driver_core::lanes::DesktopLease;
use cua_driver_core::os_backend::{AfterRelease, DeliveryOutcome, Foreground};
use cua_driver_core::screen_lock::{admit, LockScope};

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
    }
}

/// This session's [`foreground_policy`].
pub fn session_policy() -> ForegroundPolicy {
    foreground_policy(crate::desktop::desktop().attested())
}

/// What one foreground action takes to the front, and the call it serves.
pub(crate) struct Front {
    pub(crate) target: Window,
    pub(crate) options: ForegroundOptions,
    pub(crate) mode: RestoreMode,
    pub(crate) action: Arc<Action>,
}

impl Front {
    pub(crate) fn new(
        target: Window,
        options: ForegroundOptions,
        mode: RestoreMode,
        budget: Duration,
    ) -> Self {
        Self {
            target,
            options,
            mode,
            action: Action::new(budget),
        }
    }
}

/// How to give the prior focus back, by a deadline.
pub(crate) struct GiveBack(Box<dyn FnOnce(Instant) -> Result<()>>);

impl GiveBack {
    pub(crate) fn now(self) -> Result<()> {
        (self.0)(Instant::now() + CLEANUP_CAP)
    }
}

/// Save the prior focus, focus the target and read it back. `save` returns
/// `None` when the target already has the focus, which leaves nothing to give
/// back. Once `focus` was asked, the focus may have moved even when the
/// adapter could not confirm it, so a failure gives it back here. A direct
/// host never reads a prior window: its focus step gets no saved state.
pub(crate) fn take_focus<A: 'static, S: 'static>(
    mut adapter: A,
    save: impl FnOnce(&mut A) -> Result<Option<S>>,
    focus: impl FnOnce(&mut A, Option<&S>) -> Result<()>,
    restore: impl FnOnce(&mut A, S, Instant) -> Result<()> + 'static,
) -> Result<Option<GiveBack>> {
    if DesktopMode::foreground() {
        return focus(&mut adapter, None).map(|()| None);
    }
    let Some(saved) = save(&mut adapter)? else {
        return Ok(None);
    };
    let focused = focus(&mut adapter, Some(&saved));
    let back = GiveBack(Box::new(move |until| restore(&mut adapter, saved, until)));
    let Err(error) = focused else {
        return Ok(Some(back));
    };
    Err(match back.now() {
        Ok(()) => error,
        Err(restore) => {
            let note = format!("{error}; the prior focus also could not be restored: {restore:#}");
            error.context(note)
        }
    })
}

/// The exact target window in front, for one call at a time. Dropping it gives
/// back the focus it took, then lets the next call in.
pub(crate) struct ForegroundGuard {
    held: Held,
    lease: Option<DesktopLease>,
    action: Option<Arc<Action>>,
    target: Window,
    mode: RestoreMode,
    /// The input went out, so [`RestoreMode::KeepFocused`] keeps the focus.
    sent: Cell<bool>,
    later: RefCell<Vec<AfterRelease>>,
    /// Why the prior focus did not come back.
    lost: Arc<OnceLock<String>>,
}

enum Held {
    /// The input activates its target itself and leaves it focused.
    Nothing,
    X11(Box<X11Front>),
    /// Focused and confirmed by the compositor's adapter, or, where the
    /// compositor gates input, focused inside the gate by [`ForegroundGuard::run`].
    Wayland(Option<GiveBack>),
}

impl ForegroundGuard {
    /// Take `target` to the front and prove it is there. Refused before any
    /// input when no adapter can confirm it, or the session is locked.
    pub(crate) fn acquire(
        req: Request<'_>,
        target: Window,
        options: ForegroundOptions,
        mode: RestoreMode,
    ) -> Result<Self> {
        admit_lock(LockScope::TargetBoundInput, None)?;
        let x11 = crate::desktop::desktop() == Desktop::X11;
        let borrows = match mode {
            RestoreMode::LeaveFocused => false,
            RestoreMode::KeepFocused => !x11,
            RestoreMode::RestorePrevious => true,
        };
        let lease = (borrows && !DesktopMode::foreground())
            .then(|| hold_lane(req))
            .transpose()?;
        let req = Request {
            transaction: lease.as_ref().or(req.transaction),
            target: Some(target),
            ..req
        };
        let held = if mode == RestoreMode::LeaveFocused {
            Held::Nothing
        } else if x11 {
            Held::X11(Box::new(X11Front::acquire(req, target.id, options, mode)?))
        } else {
            Held::Wayland(compositor::focus(req, target)?)
        };
        Ok(Self {
            held,
            action: req.action.cloned(),
            lease,
            target,
            mode,
            sent: Cell::new(false),
            later: RefCell::default(),
            lost: Arc::default(),
        })
    }

    pub(crate) fn request(&self) -> Request<'_> {
        Request {
            action: self.action.as_ref(),
            target: Some(self.target),
            gate: None,
            transaction: self.lease.as_ref(),
        }
    }

    /// Send input to the window in front.
    pub(crate) fn run<T>(&self, body: impl FnOnce(Request<'_>) -> Result<T>) -> Result<T> {
        let Window { pid, id } = self.target;
        let done = match &self.held {
            Held::Nothing => body(self.request()),
            Held::X11(front) => front.worker.run(|| body(self.request())),
            Held::Wayland(_) => gate::bound(self.request(), Some(id), |req| {
                if let Some(gate) = req.gate {
                    gate.activate(req, Some(pid))?;
                }
                if LockScope::WindowInput.needs_probe() {
                    admit_lock(LockScope::WindowInput, compositor::holds_keyboard(id))?;
                }
                body(req)
            }),
        };
        self.sent.set(done.is_ok());
        done
    }

    /// Judge the outcome once more after the focus was given back.
    pub(crate) fn later(
        &self,
        judge: impl FnOnce(DeliveryOutcome) -> DeliveryOutcome + Send + 'static,
    ) {
        self.later.borrow_mut().push(Box::new(judge));
    }
}

impl Drop for ForegroundGuard {
    fn drop(&mut self) {
        let Held::Wayland(back) = &mut self.held else {
            return;
        };
        let keep = self.mode == RestoreMode::KeepFocused && self.sent.get();
        let Some(back) = back.take().filter(|_| !keep) else {
            return;
        };
        if let Err(error) = back.now() {
            tracing::warn!("the prior focus could not be restored: {error:#}");
            let _ = self.lost.set(format!(
                "The window that had the focus did not get it back: {error}."
            ));
        }
    }
}

impl Foreground for ForegroundGuard {
    fn after(&self) -> AfterRelease {
        let report = match &self.held {
            Held::X11(front) => Some(front.report(self.request())),
            _ => None,
        };
        let (later, lost) = (self.later.take(), self.lost.clone());
        Box::new(move |sent| {
            let sent = match &report {
                Some(report) => with_foreground_report(sent, report),
                None => sent,
            };
            let sent = later.into_iter().fold(sent, |sent, judge| judge(sent));
            sent.noted(lost.get().cloned())
        })
    }
}

/// An X11 window that holds the active window and the input focus. Its worker
/// gives the focus back.
struct X11Front {
    activated: Activated,
    saved: Option<Arc<FocusSnapshot>>,
    worker: Worker,
    target: Window,
}

impl X11Front {
    fn acquire(
        req: Request<'_>,
        xid: u64,
        opts: ForegroundOptions,
        mode: RestoreMode,
    ) -> Result<Self> {
        let front = |activated, saved, worker, pid: Option<u32>| Self {
            activated,
            saved,
            worker,
            target: Window {
                pid: pid.unwrap_or_default(),
                id: xid,
            },
        };
        if DesktopMode::foreground() {
            let worker = Worker::direct()?;
            let activated = x11::activate(req, xid, opts, true)?;
            activated.validate(&worker)?;
            return Ok(front(activated, None, worker, None));
        }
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
        Ok(front(activated, saved, worker, target_pid))
    }

    /// Where the focus and the target's windows ended up. A menu that is open
    /// keeps the focus.
    fn report(&self, req: Request<'_>) -> x11::ForegroundReport {
        let mut report = self.activated.report(req);
        if let Some(saved) = &self.saved {
            report.menu_open = popup_after(&**saved, self.target);
        }
        report
    }
}

/// Hold the desktop lane for the request's action. A fresh confirmation inside
/// a running one borrows the outer lease.
pub(crate) fn hold_lane(req: Request<'_>) -> Result<DesktopLease> {
    hold(req.transaction, || {
        req.admit(|| ())?;
        req.pause(POLL);
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_direct_request_never_waits_past_its_action() {
        let unbound = Request::default().deadline(Duration::from_secs(5));
        assert!(unbound > Instant::now() + Duration::from_secs(4));
        let action = Action::new(Duration::from_millis(20));
        assert!(Request::new(&action).deadline(Duration::from_secs(5)) <= action.deadline());
    }

    #[test]
    fn x11_gives_every_focus_back_and_wayland_leaves_what_a_popup_needs() {
        use RestoreMode::{KeepFocused, LeaveFocused, RestorePrevious};
        let compositors = [
            Compositor::Injected,
            Compositor::Hyprland,
            Compositor::Niri,
            Compositor::Other,
        ];
        let x11 = std::iter::once(Desktop::X11).chain(compositors.map(Desktop::XWayland));
        for desktop in x11 {
            let policy = foreground_policy(desktop);
            for mode in [policy.typing, policy.key, policy.gesture, policy.menu] {
                assert_eq!(mode, RestorePrevious, "{desktop:?}");
            }
            // The X11 restore looks for the menu itself.
            for button in [1, 2, 3] {
                assert_eq!(policy.click_of(button), RestorePrevious, "{desktop:?}");
            }
        }
        for desktop in compositors.map(Desktop::Wayland) {
            let policy = foreground_policy(desktop);
            for mode in [
                policy.typing,
                policy.key,
                policy.click_of(1),
                policy.click_of(2),
            ] {
                assert_eq!(mode, RestorePrevious, "{desktop:?}");
            }
            assert_eq!(policy.click_of(3), KeepFocused, "{desktop:?}");
            assert_eq!(policy.menu, LeaveFocused, "{desktop:?}");
            let niri = desktop == Desktop::Wayland(Compositor::Niri);
            let gesture = if niri { RestorePrevious } else { LeaveFocused };
            assert_eq!(policy.gesture, gesture, "{desktop:?}");
        }
    }

    /// The steps a guard over a fake adapter took, with `mode` and a body that
    /// `sends` or fails.
    fn steps(
        mode: RestoreMode,
        sends: bool,
        restores: bool,
    ) -> (Vec<&'static str>, Option<String>) {
        let events = std::rc::Rc::new(RefCell::new(Vec::new()));
        let log = events.clone();
        let back = take_focus(
            events.clone(),
            |_| Ok(Some("prior")),
            |events, saved| {
                assert_eq!(saved, Some(&"prior"));
                events.borrow_mut().push("focus");
                Ok(())
            },
            move |events, _, _| {
                events.borrow_mut().push("restore");
                anyhow::ensure!(restores, "it closed");
                Ok(())
            },
        );
        let guard = ForegroundGuard {
            held: Held::Wayland(back.unwrap()),
            lease: None,
            action: None,
            target: Window { pid: 1, id: 2 },
            mode,
            sent: Cell::new(sends),
            later: RefCell::default(),
            lost: Arc::default(),
        };
        let after = guard.after();
        drop(guard);
        use cua_driver_core::action_record::{ActionTransport, ActualDelivery};
        let sent = DeliveryOutcome::sent(ActionTransport::LinuxLibei, ActualDelivery::Foreground);
        let note = after(sent).notes.pop().map(|note| note.into_owned());
        let steps = log.borrow().clone();
        (steps, note)
    }

    #[test]
    fn a_kept_focus_is_given_back_only_when_nothing_was_sent() {
        use RestoreMode::{KeepFocused, RestorePrevious};
        assert_eq!(steps(KeepFocused, true, true).0, ["focus"]);
        for (mode, sends) in [(KeepFocused, false), (RestorePrevious, true)] {
            assert_eq!(steps(mode, sends, true), (vec!["focus", "restore"], None));
        }
        let (_, note) = steps(RestorePrevious, true, false);
        assert!(note.is_some_and(|note| note.contains("it closed")));
    }

    #[test]
    fn a_focus_that_was_not_confirmed_is_given_back_at_once() {
        let restored = std::rc::Rc::new(Cell::new(false));
        let taken = take_focus(
            restored.clone(),
            |_| Ok(Some(())),
            |_, _| anyhow::bail!("foreground_unavailable: not activated"),
            |restored, (), _| {
                restored.set(true);
                Ok(())
            },
        );
        let error = taken.err().expect("refused").to_string();
        assert!(restored.get() && error.starts_with("foreground_unavailable:"));
    }
}

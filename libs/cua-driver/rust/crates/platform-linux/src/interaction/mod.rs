// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The layer every Linux compositor adapter shares: the lock, identity,
//! delivery, freshness, reach, motion and restore rules in [`policy`], the one
//! foreground transaction entry point, the deadline rule, the focus
//! read-back loop and the settle loop. Wayland adapters supply mechanical
//! save, focus and restore steps to the one transaction; X11 supplies
//! activate and report steps. Adapters measure geometry; niri's output and
//! placement limits stay in its pointer gate.

use std::time::{Duration, Instant};

use anyhow::Result;

use crate::input::{FocusGuardReport, ForegroundOptions, ForegroundReport};
use crate::session::{Backend, Compositor};

pub mod facts;
pub mod policy;

use cua_driver_core::action_record::{ActionExecutionRecord, ActionTransport, ActualDelivery};
use cua_driver_core::protocol::ToolResult;
use serde_json::Value;

/// Only preparation may return Outcome::NotApplicable. There is no retry
/// transition out of a dispatch, including on a lost or partial reply.
pub(crate) struct Prepared<'a, T = ()> {
    transport: ActionTransport,
    send: Box<dyn FnOnce() -> Result<T> + 'a>,
}

pub(crate) enum Dispatched<T> {
    Sent(ActionTransport, T),
    Unknown(ActionTransport, anyhow::Error),
}

#[derive(Debug)]
pub(crate) struct DeliveryUnknown(pub ActionTransport, String);

impl std::fmt::Display for DeliveryUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}. Input on {:?} may have been delivered, verify the result before retrying",
            self.1, self.0
        )
    }
}

impl<'a, T> Prepared<'a, T> {
    pub(crate) fn new(transport: ActionTransport, send: impl FnOnce() -> Result<T> + 'a) -> Self {
        Self {
            transport,
            send: Box::new(send),
        }
    }
    pub(crate) fn dispatch(self) -> Result<Dispatched<T>> {
        crate::input::action::admit(|| ())?;
        Ok(match (self.send)() {
            Ok(value) => Dispatched::Sent(self.transport, value),
            Err(error) => Dispatched::Unknown(self.transport, error),
        })
    }
}

impl<T> Dispatched<T> {
    pub(crate) fn finish(self) -> Result<(ActionTransport, T)> {
        match self {
            Self::Sent(transport, value) => Ok((transport, value)),
            Self::Unknown(transport, error) => {
                let detail = error.to_string();
                Err(error.context(DeliveryUnknown(transport, detail)))
            }
        }
    }
}

pub(crate) fn recorded(
    mut result: ToolResult,
    tool: &str,
    args: &Value,
    transport: ActionTransport,
    delivery: ActualDelivery,
) -> ToolResult {
    if let Some(record) = &mut result.action_record {
        record.transport = transport;
    } else {
        let evidence = result.structured_content.as_ref().unwrap_or(&Value::Null);
        result.action_record =
            ActionExecutionRecord::from_dispatch(tool, args, evidence, transport, Some(delivery));
    }
    result
}

/// Refuse an operation of `scope` the session lock does not admit.
/// `focused` is the target's exact focus, read back right before dispatch.
pub fn admit_lock(scope: policy::Scope, focused: facts::Fact<bool>) -> Result<()> {
    let facts = facts::Facts {
        locked: facts::locked(),
        focused,
    };
    policy::lock(scope, &facts)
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
    /// `press_key` and `hotkey`.
    pub key: RestoreMode,
    /// `click`.
    pub click: RestoreMode,
    /// `double_click`, `scroll` and `drag`.
    pub gesture: RestoreMode,
    /// `right_click` and `set_value`, whose input opens a menu or popup that
    /// giving focus back would close. The X11 restore detects that popup and
    /// keeps the target focused; the Wayland adapters cannot.
    pub menu: RestoreMode,
    /// The browser setup and consent flows, which act for the driver rather
    /// than the agent.
    pub setup: RestoreMode,
}

/// The one table of foreground restore rules. XWayland takes the X11 input
/// routes, so it reads the X11 row.
pub fn foreground_policy(desktop: Option<Compositor>) -> ForegroundPolicy {
    use RestoreMode::{LeaveFocused as Leave, RestorePrevious as Restore};
    match desktop {
        // niri restores the prior focus after gestures, as after clicks.
        Some(Compositor::Niri) => ForegroundPolicy {
            typing: Restore,
            key: Restore,
            click: Restore,
            gesture: Restore,
            menu: Leave,
            setup: Restore,
        },
        // On X11 every foreground action gives the active window back. Input
        // that opens a menu still leaves it open: the restore sees the menu's
        // popup and keeps the target focused.
        None => ForegroundPolicy {
            typing: Restore,
            key: Restore,
            click: Restore,
            gesture: Restore,
            menu: Restore,
            setup: Restore,
        },
        // The Wayland adapters do not detect a menu and would close it.
        Some(_) => ForegroundPolicy {
            typing: Restore,
            key: Restore,
            click: Restore,
            gesture: Leave,
            menu: Leave,
            setup: Restore,
        },
    }
}

/// This session's [`foreground_policy`].
pub fn session_policy() -> ForegroundPolicy {
    foreground_policy(crate::session::current().native())
}

/// Run `body` with the exact `pid`/`window_id` pair focused. On Wayland a
/// compositor adapter confirms the pair and restores the prior focus
/// afterwards; global input is refused when no adapter can confirm it. On
/// X11 [`with_x11_foreground`] activates the window and restores the prior
/// focus afterwards. [`RestoreMode::LeaveFocused`] runs `body` as it is: it
/// activates the target itself and leaves it focused.
pub fn with_target_foreground<T>(
    pid: u32,
    window_id: u64,
    mode: RestoreMode,
    body: impl FnOnce() -> Result<T>,
) -> Result<T> {
    use crate::wayland::{
        bind_foreground_target, kwin_helper, niri, shell_helper, sway_ipc, umbriel_ipc,
    };
    if let RestoreMode::LeaveFocused = mode {
        admit_lock(
            policy::Scope::TargetBoundInput,
            facts::Fact::Unknown("the body activates the target itself".into()),
        )?;
        return body();
    }
    if crate::session::backend() == Backend::X11 {
        return with_x11_foreground(window_id, ForegroundOptions::pointer(), mode, body)
            .map(|(value, _report)| value);
    }
    let body = || {
        let focused = if crate::session::native_is(crate::session::Compositor::Niri) {
            match niri::keyboard_focus() {
                Ok(focused) => facts::Fact::Known(focused == Some(window_id)),
                Err(error) => facts::Fact::Unknown(format!("{error:#}")),
            }
        } else {
            facts::Fact::Known(true)
        };
        admit_lock(policy::Scope::WindowInput, focused)?;
        body()
    };
    let _target_guard = bind_foreground_target(pid, window_id);
    let confirm = || operation_deadline(FOCUS_CONFIRM_CAP);
    if crate::session::native_is(crate::session::Compositor::Niri) {
        return transaction(
            &mut niri::ipc(),
            |ipc| niri::save_focus(ipc, pid, window_id),
            |ipc, saved| niri::focus_saved(ipc, saved, niri::FOCUS_CONFIRM_TIMEOUT),
            body,
            niri::restore_saved,
        );
    }
    if let Some(window) = sway_ipc::window_for_id(window_id) {
        policy::identity(
            &(pid, window_id),
            &facts::Fact::Known(Some((window.pid, window.id))),
        )?;
        return transaction(
            &mut (),
            |()| {
                let prior = sway_ipc::focused(confirm())?;
                if policy::focused(&(pid, window_id), &facts::Fact::Known(prior)) {
                    return Ok(None);
                }
                Ok(Some(prior))
            },
            |(), _| sway_ipc::focus(pid, window_id, confirm()),
            body,
            |(), prior, cleanup| {
                prior.map_or(Ok(()), |(pid, prior)| sway_ipc::focus(pid, prior, cleanup))
            },
        );
    }
    if let Some(window) = umbriel_ipc::window_for_id(window_id) {
        policy::identity(
            &(pid, window_id),
            &facts::Fact::Known(Some((window.pid, window.id))),
        )?;
        return transaction(
            &mut (),
            |()| {
                let prior = umbriel_ipc::focused(confirm())?;
                if policy::focused(&(pid, window_id), &facts::Fact::Known(prior)) {
                    return Ok(None);
                }
                Ok(Some(prior))
            },
            |(), _| umbriel_ipc::focus(pid, window_id, confirm()),
            body,
            |(), prior, cleanup| {
                prior.map_or(Ok(()), |(pid, prior)| {
                    umbriel_ipc::focus(pid, prior, cleanup)
                })
            },
        );
    }
    if crate::wayland::is_kwin_window(window_id) {
        use crate::wayland::{kwin_capture, kwin_gate};
        crate::wayland::refuse_kwin_input(window_id)?;
        let owner_id = kwin_capture::popup_owner(window_id)
            .and_then(|owner_uuid| kwin_capture::known_id_for(&owner_uuid));
        // Activation runs inside the input gate, so focus confirmed for the
        // target stays bound to it: input that would reach another window if
        // focus moves again is held back and fails the call.
        return transaction(
            &mut (),
            |()| {
                Ok(Some(kwin_restore_target(
                    window_id,
                    kwin_gate::active_window()?,
                    owner_id,
                )))
            },
            |(), _| Ok(()),
            || {
                kwin_gate::gated(window_id, || {
                    kwin_gate::activate_for_input(window_id, Some(pid))?;
                    body()
                })
            },
            |(), prior, _cleanup| prior.map_or(Ok(()), |prior| kwin_capture::activate(prior, None)),
        );
    }
    if kwin_helper::trusted_window_for_id(pid, window_id).is_some() {
        // A helper token has no activation route; KWin input goes through the
        // window handles of the KWin capture adapter above.
        policy::delivery(&facts::Fact::Known(false))?;
    }
    if shell_helper::trusted_window_for_id(pid, window_id).is_some() {
        return transaction(
            &mut (),
            |()| {
                let prior = shell_helper::trusted_focus(confirm())?;
                if policy::focused(&(Some(pid), window_id), &facts::Fact::Known(prior)) {
                    return Ok(None);
                }
                policy::restore(facts::Fact::Known(
                    prior.and_then(|(pid, id)| pid.map(|pid| (pid, id))),
                ))
                .map(Some)
            },
            |(), _| shell_helper::trusted_focus_window(pid, window_id, confirm()),
            body,
            |(), (pid, prior), cleanup| shell_helper::trusted_focus_window(pid, prior, cleanup),
        );
    }
    anyhow::bail!(
        "foreground_unavailable: no trusted Wayland compositor adapter can confirm exact target window {window_id} for pid {pid}; no global keyboard input was sent"
    )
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
    xid: u64,
    opts: ForegroundOptions,
    mode: RestoreMode,
    body: impl FnOnce() -> Result<T>,
) -> Result<(T, ForegroundReport)> {
    use crate::input::{focus_guard::FocusSnapshot, foreground};
    use cua_driver_core::desktop_state::{Dispatch, Mode, Release, Window, Worker};
    let _transaction = (mode == RestoreMode::RestorePrevious)
        .then(hold_transaction)
        .transpose()?;
    let target_pid = crate::x11::window_pid(xid).or(opts.target_pid);
    let target = Window {
        pid: target_pid.unwrap_or_default(),
        id: xid,
    };
    let retained = matches!(Dispatch::current().focus_guard(),
        Some((Mode::Active | Mode::Borrowed, window)) if window == target);
    let prior = if !retained && mode == RestoreMode::RestorePrevious {
        Some(FocusSnapshot::capture().ok_or_else(|| {
            anyhow::anyhow!(
                "{}: the prior X11 focus could not be read, so nothing was focused",
                foreground::CODE_UNAVAILABLE
            )
        })?)
    } else {
        None
    };
    let saved = prior
        .as_ref()
        .map(FocusSnapshot::previous)
        .unwrap_or_default();
    let borrowed = saved.id != 0 && saved.id != xid;
    let batched = cua_driver_core::step_pacing::in_batch();
    let worker = Worker::begin_with_modal_guard(
        target,
        saved,
        if borrowed {
            Mode::Borrowed
        } else {
            Mode::Active
        },
        {
            let prior = prior.clone();
            move |release| {
                if let Some(saved) = prior.filter(|p| p.previous_focus_window().is_some()) {
                    if borrowed && (batched || release == Release::Interrupted) {
                        saved.menu_after(xid as u32, target_pid);
                    }
                    let restored = saved.restore_after_foreground(target_pid);
                    if let Some(why) = unrestored_reason(restored.as_ref()) {
                        anyhow::bail!("{why}");
                    }
                    if borrowed && restored.is_some_and(|r| r.restored) {
                        return Ok(Some(Box::new(move |dialog| {
                            saved.restore_late_dialog(target, dialog)
                        })));
                    }
                }
                Ok(None)
            }
        },
    )?;
    // Never re-activate after a loss, even between two SDK calls.
    let may_activate = worker.first && saved.id != xid;
    let activated = foreground::activate(xid, opts, may_activate)?;
    admit_lock(policy::Scope::WindowInput, facts::Fact::Known(true))?;
    activated.validate(&worker)?;
    let value = worker.run(body)?;
    let mut report = activated.report();
    if borrowed {
        if let Some(prior) = prior.filter(|_| !batched) {
            report.menu_open = prior.menu_after(xid as u32, target_pid);
        }
    }
    Ok((value, report))
}

/// The focus moved and was not given back, though the prior window still
/// exists and the action did not open a dialog over it.
fn kept_focus(r: &FocusGuardReport) -> bool {
    r.changed
        && !r.restored
        && !r.user_selection
        && r.closed_window.is_none()
        && r.modal_for.is_none()
}

/// Why an X11 foreground restore failed, or `None` when the focus is where
/// the action should leave it: given back, on the window that replaced a
/// closed prior, on a dialog the action opened over the prior window (a
/// modal blocks its parent, so giving the focus back cannot hold), or on
/// the target while a menu it opened holds the grab.
pub(crate) fn unrestored_reason(report: Option<&FocusGuardReport>) -> Option<String> {
    match report {
        None => Some("the display could not be opened".to_owned()),
        Some(r) if kept_focus(r) && r.grab_held_by.is_none() => {
            Some(format!("not_restored ({})", r.changes.join(", ")))
        }
        Some(_) => None,
    }
}

/// How long a compositor may take to apply and report a focus change.
const FOCUS_CONFIRM_CAP: Duration = Duration::from_millis(500);

/// The one foreground transaction every adapter runs: save the prior focus,
/// focus the target and read it back, run `body`, then restore the saved
/// focus within [`CLEANUP_CAP`]. `save` returns `None` when the target
/// already has focus, which runs `body` with nothing to restore. Once
/// `focus` was asked, focus may have moved even when the adapter could not
/// confirm it, so the restore runs either way. One transaction runs at a
/// time: a worker whose call timed out still gives focus back late, and a
/// retry on the same window would read that window as the prior focus and
/// lose it to the late restore.
pub(crate) fn transaction<A, S, T>(
    adapter: &mut A,
    save: impl FnOnce(&mut A) -> Result<Option<S>>,
    focus: impl FnOnce(&mut A, &S) -> Result<()>,
    body: impl FnOnce() -> Result<T>,
    restore: impl FnOnce(&mut A, S, Instant) -> Result<()>,
) -> Result<T> {
    let _transaction = hold_transaction()?;
    let Some(saved) = save(adapter)? else {
        return body();
    };
    let result = focus(adapter, &saved).and_then(|()| body());
    let cleanup = Instant::now() + CLEANUP_CAP;
    match (result, restore(adapter, saved, cleanup)) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) => Err(error),
        // The body sent its input: say so, so the caller does not repeat it.
        (Ok(_), Err(error)) => {
            Err(error.context("the input was sent, but the prior focus could not be restored"))
        }
        (Err(error), Err(restore)) => {
            let note = format!("{error}; the prior focus also could not be restored: {restore:#}");
            Err(error.context(note))
        }
    }
}

/// One foreground transaction runs at a time across threads.
static TRANSACTION: std::sync::Mutex<()> = std::sync::Mutex::new(());

std::thread_local! {
    /// Whether this thread already holds the transaction. A body that opens
    /// another foreground transaction — the libei fallback of
    /// [`crate::wayland::click_focused`] re-enters the guard after a blocking
    /// portal readiness wait — runs inside the one it already holds, so it
    /// must not wait for the mutex its own thread took.
    static HOLDS_TRANSACTION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Wait for any other foreground transaction to give focus back, then hold
/// this one until it does. The holder's waits are bounded, and a caller
/// whose own call ends stops waiting.
fn hold_transaction() -> Result<HeldTransaction> {
    let already_held = HOLDS_TRANSACTION
        .try_with(std::cell::Cell::get)
        .unwrap_or(false);
    if already_held {
        // The outer transaction already holds focus for its body, so this one
        // takes no lock and its drop must not release the outer one.
        return Ok(HeldTransaction { guard: None });
    }
    let guard = loop {
        match TRANSACTION.try_lock() {
            Ok(held) => break held,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                crate::input::action::admit(|| ())?;
                pause(POLL);
            }
        }
    };
    let _ = HOLDS_TRANSACTION.try_with(|held| held.set(true));
    Ok(HeldTransaction { guard: Some(guard) })
}

/// The foreground transaction this thread holds. Only the outermost
/// transaction locks [`TRANSACTION`]; a nested one holds nothing and releases
/// nothing, so the outer transaction still runs last.
struct HeldTransaction {
    guard: Option<std::sync::MutexGuard<'static, ()>>,
}

impl Drop for HeldTransaction {
    fn drop(&mut self) {
        let released = self.guard.take();
        if released.is_some() {
            let _ = HOLDS_TRANSACTION.try_with(|held| held.set(false));
        }
        drop(released);
    }
}

/// The one budget every cleanup gets once its action is over, even past
/// the action's deadline: held inputs are released first, then focus is
/// restored, all within this cap from the start of cleanup.
pub const CLEANUP_CAP: Duration = Duration::from_millis(500);

const POLL: Duration = Duration::from_millis(10);
const SETTLE_READS: usize = 5;
const SETTLE_INTERVAL: Duration = Duration::from_millis(30);
const SETTLE_CAP: Duration = Duration::from_secs(1);

/// The deadline of an operation capped at `cap`, never past the deadline of
/// the action bound to this thread. Cleanup that must outlive the action
/// (releases, focus restore) takes `Instant::now() + cap` instead.
pub fn operation_deadline(cap: Duration) -> Instant {
    let capped = cua_driver_core::desktop_state::Dispatch::current().limit(Instant::now() + cap);
    crate::input::action::current().map_or(capped, |action| capped.min(action.deadline()))
}

/// Sleep for `cap`, never past the deadline of the action bound to this
/// thread. Input pacing waits here, so a call out of time stops waiting.
pub fn pause(cap: Duration) {
    std::thread::sleep(operation_deadline(cap).saturating_duration_since(Instant::now()));
}

/// Read `confirmed` back until it holds or `deadline` passes. The callback
/// receives the same absolute deadline for its own round trips.
/// A compositor that accepts a request has not applied it: only the
/// read-back says it did.
pub fn confirm<E>(
    deadline: Instant,
    mut confirmed: impl FnMut(Instant) -> Result<bool, E>,
) -> Result<bool, E> {
    while Instant::now() < deadline {
        if confirmed(deadline)? {
            return Ok(Instant::now() < deadline);
        }
        std::thread::sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
    }
    Ok(false)
}

/// Read `observe` until two consecutive reads agree on `key`, a few reads a
/// fixed interval apart. Callbacks receive the action-capped deadline and
/// must bound their round trips by it; late results refuse with `unsettled`.
/// Agreeing reads do not prove an animation finished.
pub fn settled<T, K: PartialEq, E>(
    mut observe: impl FnMut(Instant) -> Result<T, E>,
    key: impl Fn(&T) -> K,
    unsettled: impl FnOnce() -> E,
) -> Result<T, E> {
    let deadline = operation_deadline(SETTLE_CAP);
    if Instant::now() >= deadline {
        return Err(unsettled());
    }
    let mut last = observe(deadline)?;
    for _ in 1..SETTLE_READS {
        if Instant::now() + SETTLE_INTERVAL > deadline {
            break;
        }
        std::thread::sleep(SETTLE_INTERVAL);
        if Instant::now() >= deadline {
            break;
        }
        let next = observe(deadline)?;
        if Instant::now() < deadline
            && policy::settled(&key(&last), &facts::Fact::Known(key(&next)))
        {
            return Ok(next);
        }
        last = next;
    }
    Err(unsettled())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::action::{bind, Action};

    #[test]
    fn a_lost_reply_cannot_select_a_second_sender() {
        use crate::routes::{first_route, Outcome};
        use ActionTransport::*;
        let mut attempts = Vec::new();
        let picked = first_route(
            "keyboard",
            &[LinuxWaylandVirtualKeyboard, LinuxWtype, LinuxLibei],
            |route| {
                attempts.push(route);
                if route == LinuxWaylandVirtualKeyboard {
                    return Outcome::NotApplicable;
                }
                Outcome::Done(Prepared::new(route, || -> Result<()> {
                    anyhow::bail!("lost reply")
                }))
            },
        )
        .unwrap();
        let error = picked.dispatch().unwrap().finish().unwrap_err();
        assert_eq!(
            error.downcast_ref::<DeliveryUnknown>().unwrap().0,
            LinuxWtype
        );
        assert_eq!(attempts, [LinuxWaylandVirtualKeyboard, LinuxWtype]);
    }

    #[test]
    fn sender_evidence_cannot_be_overridden_by_a_legacy_label() {
        use ActionTransport::*;
        for transport in [
            LinuxWaylandVirtualKeyboard,
            LinuxWtype,
            LinuxLibei,
            LinuxCuaCompositorInject,
        ] {
            let result = recorded(
                ToolResult::text("sent")
                    .with_structured(serde_json::json!({"path":"x11_xtest_fg"})),
                "hotkey",
                &serde_json::json!({"delivery_mode":"foreground"}),
                transport,
                ActualDelivery::Foreground,
            );
            assert_eq!(result.action_record.unwrap().transport, transport);
        }
    }

    #[test]
    fn a_dialog_opened_over_the_prior_window_is_not_a_failed_restore() {
        let moved = FocusGuardReport {
            changed: true,
            changes: vec!["active 0x1->0x2".into()],
            ..FocusGuardReport::default()
        };
        assert_eq!(
            unrestored_reason(Some(&moved)).as_deref(),
            Some("not_restored (active 0x1->0x2)")
        );
        let modal = FocusGuardReport {
            modal_for: Some(1),
            ..moved.clone()
        };
        assert_eq!(unrestored_reason(Some(&modal)), None);
        let restored = FocusGuardReport {
            restored: true,
            ..moved
        };
        assert_eq!(unrestored_reason(Some(&restored)), None);
        assert!(unrestored_reason(None).is_some());
    }

    #[test]
    fn the_operation_deadline_never_passes_the_bound_action() {
        let unbound = operation_deadline(Duration::from_secs(5));
        assert!(unbound > Instant::now() + Duration::from_secs(4));
        let action = Action::new(Duration::from_millis(20));
        let _bound = bind(action.clone());
        assert!(operation_deadline(Duration::from_secs(5)) <= action.deadline());
    }

    #[test]
    fn x11_restores_every_action_and_wayland_all_but_menus_and_gestures_off_niri() {
        let compositors = [
            Compositor::Injected,
            Compositor::Hyprland,
            Compositor::Niri,
            Compositor::Generic,
        ];
        let x11 = [None];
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
        for desktop in compositors.map(Some) {
            let policy = foreground_policy(desktop);
            for restored in [policy.typing, policy.key, policy.click, policy.setup] {
                assert_eq!(restored, RestoreMode::RestorePrevious, "{desktop:?}");
            }
            assert_eq!(policy.menu, RestoreMode::LeaveFocused, "{desktop:?}");
            let gesture = if desktop == Some(Compositor::Niri) {
                RestoreMode::RestorePrevious
            } else {
                RestoreMode::LeaveFocused
            };
            assert_eq!(policy.gesture, gesture, "{desktop:?}");
        }
    }

    #[test]
    fn leave_focused_runs_the_body_without_a_compositor_transaction() {
        let ran = with_target_foreground(1, 2, RestoreMode::LeaveFocused, || Ok("sent"));
        assert_eq!(ran.unwrap(), "sent");
    }

    #[test]
    fn confirm_reads_back_until_it_holds_and_never_starts_past_the_deadline() {
        let mut reads = 0;
        let deadline = Instant::now() + Duration::from_secs(1);
        let held = confirm(deadline, |received| {
            assert_eq!(received, deadline);
            reads += 1;
            Ok::<_, ()>(reads == 3)
        });
        assert_eq!((held, reads), (Ok(true), 3));
        let mut reads = 0;
        let expired = confirm(Instant::now(), |_| {
            reads += 1;
            Ok::<_, ()>(false)
        });
        assert_eq!((expired, reads), (Ok(false), 0));
        assert_eq!(
            confirm(Instant::now() + Duration::from_secs(1), |_| Err::<bool, _>(
                "unknown"
            )),
            Err("unknown")
        );
    }

    #[test]
    fn a_late_focus_read_back_does_not_confirm_delivery() {
        let deadline = Instant::now() + Duration::from_millis(10);
        assert_eq!(
            confirm(deadline, |received| {
                assert_eq!(received, deadline);
                std::thread::sleep(Duration::from_millis(20));
                Ok::<_, ()>(true)
            }),
            Ok(false)
        );
    }

    #[test]
    fn settle_stops_at_the_action_deadline() {
        let _bound = bind(Action::new(Duration::ZERO));
        let mut reads = 0;
        let moving = settled(
            |_| {
                reads += 1;
                Ok::<_, &str>(reads)
            },
            |read| *read,
            || "unsettled",
        );
        assert_eq!((moving, reads), (Err("unsettled"), 0));
    }

    #[test]
    fn a_nested_transaction_runs_inside_the_one_its_thread_holds() {
        // A GNOME click reaches `click_focused`'s libei fallback from inside
        // the foreground guard it already holds and re-enters it there. The
        // action is bound only around the nested call, as the outer caller's
        // is: binding it around the outer transaction instead would let a
        // slower test holding the process-wide lock fail this one.
        let sent = transaction(
            &mut (),
            |()| Ok(Some("prior")),
            |(), _| Ok(()),
            || {
                let _bound = bind(Action::new(Duration::from_millis(200)));
                transaction(
                    &mut (),
                    |()| Ok(Some("prior")),
                    |(), _| Ok(()),
                    || Ok("click sent"),
                    |(), _, _| Ok(()),
                )
            },
            |(), _, _| Ok(()),
        );
        assert_eq!(sent.unwrap(), "click sent");
    }

    #[test]
    fn only_the_outermost_transaction_locks_and_its_drop_releases_it() {
        let outer = hold_transaction().unwrap();
        assert!(outer.guard.is_some());
        // This thread already holds the transaction, so the nested hold never
        // waits on another thread. The action bounds it anyway: a hold that
        // waited for its own lock fails here instead of hanging the suite.
        let _bound = bind(Action::new(Duration::from_millis(200)));
        drop(hold_transaction().unwrap());
        assert!(
            outer.guard.is_some(),
            "a nested hold released the outer transaction"
        );
        let (entered, entered_rx) = std::sync::mpsc::channel();
        let other = std::thread::spawn(move || {
            let held = hold_transaction();
            entered.send(held.is_ok()).unwrap();
        });
        assert!(
            entered_rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "a second thread entered the transaction its holder still holds"
        );
        drop(outer);
        assert!(entered_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        other.join().unwrap();
    }

    #[test]
    fn settle_returns_the_first_of_two_agreeing_reads() {
        let mut reads = 0;
        let settling = settled(
            |_| {
                reads += 1;
                Ok::<_, &str>(reads.min(2))
            },
            |read| *read,
            || "unsettled",
        );
        assert_eq!(settling, Ok(2));
    }

    #[test]
    fn kwin_restore_skips_the_target_and_a_popups_verified_owner() {
        assert_eq!(kwin_restore_target(10, Some(10), None), None);
        assert_eq!(kwin_restore_target(10, Some(20), None), Some(20));
        assert_eq!(kwin_restore_target(10, Some(20), Some(20)), None);
        assert_eq!(kwin_restore_target(10, Some(30), Some(20)), Some(30));
        assert_eq!(kwin_restore_target(10, None, Some(20)), None);
    }
}

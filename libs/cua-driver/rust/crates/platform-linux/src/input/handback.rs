// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Give focus back after an action, without undoing what the action did.
//!
//! A background action must leave the user's desktop as it found it, and a
//! foreground action owes back exactly the focus it borrowed. The input
//! routes rarely move focus themselves, but the *application* may: it
//! activates its window when a menu opens, or the window manager focuses a
//! dialog it just mapped.
//!
//! The adapter saves the focus natively before the action ([`SavedFocus`])
//! and answers questions about it afterwards ([`FocusNative`]). Everything
//! decided from those answers is here: how long to watch, which moves are
//! the action's own effect and stay, which are the user's, when to give the
//! focus back, and whether it held.
//!
//! A move that stays inside the target application is not an intrusion: when
//! the target already owned the focus and opens a dialog, the user (or the
//! agent) asked for that dialog. Giving the focus back to the main window
//! there would undo the app's own behaviour and send the next pid-only
//! keystrokes to the wrong window, so it is left and reported as
//! `same_app_dialog`. A toolkit keyboard grab held by an open menu cannot be
//! undone without closing the menu, so it is reported as `grab_held_by`.

use anyhow::{bail, ensure, Result};
use cua_driver_core::desktop_state::{desktop, Dispatch, Mode, OnDialog, Release, Window, Worker};
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Even a client that answered a liveness ping can schedule a menu on a
/// toolkit timer. Only the final handback of a loan needs this check. This
/// guard is independent of the host's evidence/observation budget.
const MENU_GUARD: Duration = Duration::from_millis(220);
/// How long a window the action created may take to be mapped.
pub(crate) const MAPPING_GUARD: Duration = Duration::from_millis(900);
/// How long a focus or stacking request may take to read back.
pub(crate) const RESTORE_LIMIT: Duration = Duration::from_millis(100);
/// Fallback poll interval while waiting for an async launcher to map its
/// window or move focus. The desktop event stream wakes the wait earlier.
const ASYNC_WAIT_POLL: Duration = Duration::from_millis(25);

/// The live window system. Every method is one native read.
pub trait FocusNative: Sized {
    fn open() -> Result<Self>;
    /// Start the native event stream, so a bounded wait can wake early.
    fn subscribe(&self) {}
    /// The window the desktop focus sits on now.
    fn focused(&self) -> Option<u64>;
    /// The window the window manager records as active, even when it is gone.
    fn active(&self) -> Option<u64>;
    fn owner(&self, window: u64) -> Option<u32>;
    /// The pid a popup states for itself, without walking to its owner.
    fn popup_pid(&self, popup: u64) -> Option<u32>;
    fn viewable(&self, window: u64) -> bool;
    fn title(&self, window: u64) -> String;
    /// Time since the last input event, or `None` when it is unavailable.
    fn idle(&self) -> Option<Duration>;
    /// The dialog that holds the focus and belongs over `prior`.
    fn focused_dialog(&self, prior: u64, focused: Option<u64>) -> Option<u64>;
    /// `window` is a dialog `pid` opened itself.
    fn own_dialog(&self, pid: u32, window: u64) -> bool;
    /// `dialog` is a modal of `target`, and both still belong to its process.
    fn modal_of(&self, dialog: Window, target: Window) -> bool;
}

/// The focus an adapter saved before an action, compared with the live one.
pub trait SavedFocus {
    type Native: FocusNative;
    /// The window that held the focus and its owner. Zero is unknown.
    fn prior(&self) -> Window;
    fn captured(&self) -> Instant;
    /// What moved, in words. `strict` also reports a focus that is merely
    /// cleared: a foreground handback owes back exactly the saved focus.
    fn changes(&self, native: &Self::Native, strict: bool) -> Vec<String>;
    /// The input focus differs from the saved one.
    fn input_moved(&self, native: &Self::Native) -> bool;
    /// The recorded active window differs from the saved one.
    fn active_moved(&self, native: &Self::Native) -> bool;
    /// Only the window manager's record moved. The focus never left the
    /// saved window, so no rule about where it went applies.
    fn record_only(&self, native: &Self::Native) -> bool;
    /// Managed windows opened since the save, topmost last.
    fn new_windows(&self, native: &Self::Native) -> Vec<u64>;
    /// Popups opened since the save that hold a grab. With `owner`, not one
    /// that another process says is its own.
    fn new_popups(&self, native: &Self::Native, owner: Option<u32>) -> Vec<u64>;
    /// Ask for the saved focus again. False when the request itself failed.
    fn reassert(&self, native: &Self::Native, record_only: bool) -> bool;
}

/// What a finished action owes the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Owed {
    /// A background action: undo an intrusion, but leave a window the target
    /// application opened over its own focus.
    Intrusion,
    /// A foreground action: exactly the focus it borrowed.
    Exact,
}

fn known(pid: u32) -> Option<u32> {
    (pid != 0).then_some(pid)
}

/// Give the saved focus back when it moved, and say what happened.
/// `mapping_until` caps the wait for a window that is still being mapped.
/// `still_safe` is asked last, right before the native request.
pub fn restore<S: SavedFocus>(
    saved: &S,
    native: &S::Native,
    target_pid: Option<u32>,
    owed: Owed,
    mapping_until: Option<Instant>,
    still_safe: impl FnOnce() -> bool,
) -> FocusGuardReport {
    let prior = saved.prior();
    if prior.id == 0 {
        return FocusGuardReport::default();
    }
    let prior_owner = known(prior.pid);
    let intrusion = owed == Owed::Intrusion;
    let mut report = FocusGuardReport::default();
    let mut changes = saved.changes(native, !intrusion);
    let mut opened = saved.new_windows(native);
    let describe = |window: u64, focused| SameAppWindow {
        window,
        title: native.title(window),
        focused,
    };
    let topmost = |windows: &[u64]| {
        let owned = |w: &&u64| target_pid.is_some() && native.owner(**w) == target_pid;
        windows.iter().rev().find(owned).copied()
    };
    // When the target already owned focus, its own new window is
    // sufficient evidence without waiting for it to be focused.
    let own_window = (changes.is_empty() && prior_owner == target_pid)
        .then(|| topmost(&opened))
        .flatten();
    // A just-created window may still be waiting to be mapped. Only an
    // actual new window needs this longer guard.
    if intrusion && changes.is_empty() && !opened.is_empty() && own_window.is_none() {
        let deadline = Dispatch::current().limit(Instant::now() + MAPPING_GUARD);
        let deadline = mapping_until.map_or(deadline, |end| end.min(deadline));
        desktop().confirm(deadline, || {
            changes = saved.changes(native, false);
            opened = saved.new_windows(native);
            !changes.is_empty() || opened.is_empty()
        });
    }
    let popups = saved.new_popups(native, target_pid.filter(|_| !intrusion));
    report.grab_held_by = grabbed_by(native, &popups, target_pid);
    if changes.is_empty() {
        report.same_app_window = own_window.map(|w| describe(w, false));
        return report;
    }
    report.changed = true;
    report.changes = changes;
    // The target application opened one of its own windows while another
    // application owned the focus: the focus may still be restored below,
    // but the new window is the action's effect and is reported as such.
    let focused = native.focused();
    report.same_app_window = topmost(&opened).map(|w| describe(w, focused == Some(w)));

    let owner = focused.and_then(|w| native.owner(w));
    let record_only = saved.record_only(native);
    if !record_only && user_switched(saved, native, owner, owed) {
        report.user_selection = true;
        return report;
    }
    // The action closed the window that held the focus (Escape / OK on a
    // dialog): nothing to restore to, the desktop already moved on.
    if !native.viewable(prior.id) {
        report.closed_window = Some(prior.id);
        report.same_app_window = focused.map(|w| describe(w, true));
        return report;
    }
    // The action opened a dialog over the window that held the focus and the
    // dialog took it. A modal blocks its parent, so giving the focus back can
    // never hold, whoever owns the dialog.
    let own_dialog = |w: &u64| {
        intrusion
            && target_pid.is_none()
            && *w != prior.id
            && prior_owner.is_some_and(|pid| native.own_dialog(pid, *w))
    };
    let dialog = native.focused_dialog(prior.id, focused);
    if let Some(dialog) = dialog.or_else(|| focused.filter(own_dialog)) {
        report.modal_for = Some(prior.id);
        report.same_app_window = Some(describe(dialog, true));
        return report;
    }
    // The target owned the focus before the action *and* owns it now: it opened
    // one of its own windows. A move from a decoy (another pid) into the
    // target's dialog is a steal, as is a move from the target to anything
    // else. Unknown owners never qualify.
    let stayed = target_pid.is_some() && target_pid == prior_owner && target_pid == owner;
    if intrusion && stayed && !record_only {
        report.same_app_window = focused.map(|w| describe(w, true));
        return report;
    }
    // A popup the action opened holds a keyboard grab: restoring cannot take
    // effect until it closes, and closing it would undo the action.
    if report.grab_held_by.is_some() {
        return report;
    }

    let before = desktop().snapshot();
    let focus_changed = saved.active_moved(native) || saved.input_moved(native);
    if !still_safe() {
        report.user_selection = true;
        return report;
    }
    if saved.reassert(native, record_only) {
        let verified = || saved.changes(native, true).is_empty();
        let end = Instant::now() + RESTORE_LIMIT;
        report.restored = if focus_changed {
            desktop().confirm_focus(before, prior, end, verified)
        } else {
            desktop().confirm(end, verified)
        };
    }
    if !report.restored {
        tracing::warn!(
            "background focus guard: could not restore {:?}",
            report.changes
        );
    }
    report
}

/// The process whose popup holds a grab, as far as `popups` say it themselves,
/// else `pid`.
fn grabbed_by<N: FocusNative>(native: &N, popups: &[u64], pid: Option<u32>) -> Option<u32> {
    let stated = popups.iter().find_map(|w| native.popup_pid(*w));
    stated.or(pid.filter(|_| !popups.is_empty()))
}

/// The user, not the action, chose the current focus. A background guard
/// must also yield when the user chose the guarded target itself. In the
/// foreground the driver's own input resets the idle clock, so activity
/// after the last send is required.
fn user_switched<S: SavedFocus>(
    saved: &S,
    native: &S::Native,
    current: Option<u32>,
    owed: Owed,
) -> bool {
    if current.is_none() || current == known(saved.prior().pid) {
        return false;
    }
    let background = owed == Owed::Intrusion;
    let since = match background {
        true => Some(saved.captured()),
        false => desktop().last_foreground_input(),
    };
    since.is_some_and(|since| user_activity_after_input(background, since.elapsed(), native.idle()))
}

fn user_activity_after_input(background: bool, elapsed: Duration, idle: Option<Duration>) -> bool {
    match idle {
        None => background,
        Some(idle) if background => idle <= elapsed + Duration::from_millis(2),
        // Idle time is quantized to milliseconds and an injected event can
        // remain in flight after admission. Do not attribute our own tap to
        // the user.
        Some(idle) => idle + Duration::from_millis(10) < elapsed,
    }
}

/// [`restore`] for a background action. When `wait_until` is set, first
/// waits up to it (further clamped by the current operation deadline) for
/// focus drift, a new window, or closure of the prior window. Used after an
/// asynchronous launcher returns before its handler's window opens. Callers
/// crossing a blocking worker resolve `wait_until` on the originating task.
pub(crate) fn restore_if_changed<S: SavedFocus>(
    saved: &S,
    target_pid: Option<u32>,
    wait_until: Option<Instant>,
) -> FocusGuardReport {
    if saved.prior().id == 0 {
        return FocusGuardReport::default();
    }
    let Ok(native) = S::Native::open() else {
        return FocusGuardReport::default();
    };
    let limit = wait_until.map(|deadline| Dispatch::current().limit(deadline));
    if let Some(limit) = limit.filter(|limit| *limit > Instant::now()) {
        native.subscribe();
        desktop().poll(limit, ASYNC_WAIT_POLL, || {
            (!saved.changes(&native, false).is_empty()
                || !saved.new_windows(&native).is_empty()
                || !native.viewable(saved.prior().id))
            .then_some(())
        });
    }
    let owed = Owed::Intrusion;
    restore(saved, &native, target_pid, owed, wait_until, || true)
}

/// The process whose popup opened after a foreground action on `target`, or
/// `None` once the focus left `target` or no popup appeared in time.
pub(crate) fn popup_after<S: SavedFocus>(saved: &S, target: Window) -> Option<u32> {
    let native = S::Native::open().ok()?;
    let pid = known(target.pid);
    let mut popup = None;
    desktop().confirm(desktop().guard_until(MENU_GUARD), || {
        let popups = saved.new_popups(&native, pid);
        popup = grabbed_by(&native, &popups, pid);
        popup.is_some() || native.active().is_some_and(|w| w != target.id)
    });
    popup
}

/// The prior was already returned. Only a newly active modal of this target
/// can justify a second correction. Unavailable idle information, a menu, a
/// user selection or a reused window id vetoes it.
fn restore_late_dialog<S: SavedFocus>(saved: &S, target: Window, dialog: Window) -> Result<()> {
    let native = S::Native::open()?;
    let Some(sent) = desktop().last_foreground_input() else {
        return Ok(());
    };
    let prior = saved.prior();
    // The focus notice may arrive before the prior (or cleared) active
    // window is replaced. Wait only for this selection.
    let selected = desktop().until(Instant::now() + RESTORE_LIMIT, |_| {
        if !desktop().late_dialog_selected(dialog)? {
            return Some(false);
        }
        let active = native.active()?;
        (active != prior.id).then_some(active == dialog.id)
    });
    if selected != Some(true)
        || !native.modal_of(dialog, target)
        || native.owner(prior.id) != known(prior.pid)
    {
        return Ok(());
    }
    let report = restore(saved, &native, known(target.pid), Owed::Exact, None, || {
        native
            .idle()
            .is_some_and(|idle| !user_activity_after_input(false, sent.elapsed(), Some(idle)))
            && native.active() == Some(dialog.id)
            && desktop().late_dialog_selected(dialog) == Some(true)
    });
    report.verify()
}

/// Focus an action holds on loan from the user.
pub(crate) struct Borrowed<S> {
    pub worker: Worker,
    /// Only a single borrowed call needs the saved focus, for an immediate
    /// menu report.
    pub saved: Option<Arc<S>>,
    /// Never reactivate a lost target between SDK calls.
    pub may_activate: bool,
}

/// Let the desktop worker own restoration for the entire loan, including
/// failed activation, cancelled batches and dialogs arriving after handback.
/// `capture` reads the focus to give back, when `restore_prior` asks for it
/// and this request does not already hold `target`.
pub(crate) fn borrow<S: SavedFocus + Send + Sync + 'static>(
    target: Window,
    restore_prior: bool,
    capture: impl FnOnce() -> Result<S>,
) -> Result<Borrowed<S>> {
    let retained = matches!(Dispatch::current().focus_guard(),
        Some((Mode::Active | Mode::Borrowed, window)) if window == target);
    let prior = (!retained && restore_prior)
        .then(capture)
        .transpose()?
        .map(Arc::new);
    let window = prior.as_deref().map(S::prior).unwrap_or_default();
    let borrowed = window.id != 0 && window.id != target.id;
    let report_menu = borrowed && !cua_driver_core::pacing::in_batch();
    let saved = prior.as_ref().filter(|_| report_menu).cloned();
    let mode = if borrowed {
        Mode::Borrowed
    } else {
        Mode::Active
    };
    let worker = Worker::begin_with_modal_guard(target, window, mode, move |release| {
        let Some(saved) = prior.filter(|p| p.prior().id != 0) else {
            return Ok(None);
        };
        if borrowed && (!report_menu || release == Release::Interrupted) {
            popup_after(&*saved, target);
        }
        let Ok(native) = S::Native::open() else {
            bail!("the display could not be opened");
        };
        let pid = known(target.pid);
        let report = restore(&*saved, &native, pid, Owed::Exact, None, || true);
        report.verify()?;
        let late = move |dialog| restore_late_dialog(&*saved, target, dialog);
        Ok((borrowed && report.restored).then(|| Box::new(late) as OnDialog))
    })?;
    let may_activate = worker.first && window.id != target.id;
    Ok(Borrowed {
        worker,
        saved,
        may_activate,
    })
}

/// Run `body` (a background delivery) between the saved focus and a restore.
/// The restore runs whether or not the body succeeded: a delivery that fails
/// after it opened a popup or let the app take the focus must still give the
/// focus back. The body's error still propagates; the guard only adds its
/// report on success. `until` caps the wait for a window still being mapped.
pub(crate) fn guard_background<S: SavedFocus + Send + Sync + 'static, T>(
    saved: S,
    native: &S::Native,
    target: Window,
    until: Option<Instant>,
    body: impl FnOnce() -> Result<T>,
) -> Result<(T, FocusGuardReport)> {
    let saved = Arc::new(saved);
    let prior = saved.prior();
    let target_pid = known(target.pid);
    let worker = Worker::begin(target, prior, Mode::Background, {
        let saved = saved.clone();
        move |release| {
            let native = S::Native::open()?;
            let owner = || native.focused().and_then(|w| native.owner(w));
            // A modal/Stop can arrive while the toolkit is still mapping
            // a new window. A terminating process cannot leave a passive
            // watch behind. Await the actual change before handing back.
            let prior_closed = prior.id != 0 && !native.viewable(prior.id);
            let wait = handback_wait(release, prior_closed, saved.input_moved(&native));
            desktop().confirm(Instant::now() + wait, || owner() != known(prior.pid));
            let current = owner();
            if current != known(prior.pid)
                && (release != Release::LateReaction
                    || (current.is_some() && current == target_pid))
                && !user_switched(&*saved, &native, current, Owed::Intrusion)
            {
                let report = restore(&*saved, &native, target_pid, Owed::Intrusion, None, || true);
                ensure!(
                    report.verify().is_ok(),
                    "background target retained the focus"
                );
            }
            Ok(())
        }
    })?;
    worker.validate(|| {
        ensure!(
            native.focused().unwrap_or_default() == prior.id,
            "focus changed before background input"
        );
        if let (Some(pid), true) = (target_pid, target.id != 0) {
            ensure!(
                native.owner(target.id).is_none_or(|owner| owner == pid),
                "background window changed owner"
            );
        }
        Ok(())
    })?;
    restore_after(
        || worker.run(body),
        || restore(&*saved, native, target_pid, Owed::Intrusion, until, || true),
    )
}

/// Run `body`, then `restore` on every exit path, and only then propagate
/// the body's error.
fn restore_after<T, R>(
    body: impl FnOnce() -> Result<T>,
    restore: impl FnOnce() -> R,
) -> Result<(T, R)> {
    let outcome = body();
    let report = restore();
    Ok((outcome?, report))
}

/// How long a background handback waits for the change that ended the action.
fn handback_wait(release: Release, prior_closed: bool, input_moved: bool) -> Duration {
    if prior_closed {
        Duration::ZERO
    } else if release == Release::Interrupted {
        MENU_GUARD
    } else if input_moved {
        RESTORE_LIMIT
    } else {
        Duration::ZERO
    }
}

// ── The report ───────────────────────────────────────────────────────────────

/// A window of the target application that appeared or took the focus.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SameAppWindow {
    pub window: u64,
    pub title: String,
    /// It received the desktop focus (else it was merely mapped).
    pub focused: bool,
}

/// Outcome of the post-action check and restore.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FocusGuardReport {
    /// The core focus, active window or stacking top moved after the action.
    pub changed: bool,
    /// They were moved back (verified stable) before the tool returned.
    pub restored: bool,
    /// The user selected the current foreground during delivery.
    pub user_selection: bool,
    /// Human-readable list of what moved (`focus 0x..->0x..`, ...).
    pub changes: Vec<String>,
    /// A new override-redirect popup (menu, combo list) appeared, so its
    /// toolkit now holds a keyboard grab that cannot be released without
    /// closing it; the pid that owns it (falls back to the action's target).
    pub grab_held_by: Option<u32>,
    /// The target application opened (and possibly focused) one of its own
    /// windows; the guard left it alone.
    pub(crate) same_app_window: Option<SameAppWindow>,
    /// The window that held the focus before the action no longer exists
    /// (the action closed a dialog); there is nothing to restore to, the
    /// focus went to `same_app_window` / wherever the WM put it.
    pub closed_window: Option<u64>,
    /// The action opened a dialog transient for the window that held the
    /// focus (`WM_TRANSIENT_FOR`), and the dialog took the focus: that window
    /// is blocked by the dialog, so the focus was left on it. The dialog is
    /// `same_app_window`.
    pub modal_for: Option<u64>,
}

impl FocusGuardReport {
    /// What became of the focus, once something moved.
    pub fn outcome(&self) -> Option<&'static str> {
        let own_focused = self.same_app_window.as_ref().is_some_and(|w| w.focused);
        let outcomes = [
            (self.user_selection, "user_selection"),
            (self.closed_window.is_some(), "window_closed"),
            (self.modal_for.is_some(), "modal_dialog"),
            (own_focused, "same_app_dialog"),
            (self.restored, "restored"),
            (self.grab_held_by.is_some(), "grab_held"),
            (true, "not_restored"),
        ];
        let known = outcomes.iter().find(|(holds, _)| *holds)?;
        self.changed.then_some(known.1)
    }

    pub fn to_json(&self) -> serde_json::Value {
        let mut v = json!({
            "focus_changed": self.changed,
            "focus_restored": self.restored,
        });
        if let Some(outcome) = self.outcome() {
            v["focus_outcome"] = json!(outcome);
        }
        if !self.changes.is_empty() {
            v["focus_changes"] = json!(self.changes);
        }
        if let Some(pid) = self.grab_held_by {
            v["grab_held_by"] = json!(pid);
        }
        if let Some(closed) = self.closed_window {
            v["focus_window_closed"] = json!(closed);
        }
        if let Some(parent) = self.modal_for {
            v["focus_modal_for"] = json!(parent);
        }
        if let Some(window) = &self.same_app_window {
            v["app_window_opened"] = json!({
                "window_id": window.window,
                "title": window.title,
                "focused": window.focused,
            });
        }
        v
    }

    /// Publish the report beside the facts of a call or refusal.
    pub(crate) fn add_to(&self, fields: &mut serde_json::Value) {
        for (key, value) in self.to_json().as_object().into_iter().flatten() {
            fields[key] = value.clone();
        }
        if let Some(detail) = self.evidence() {
            fields["evidence"] = json!([{"kind": "window_change", "detail": detail}]);
        }
    }

    /// The window change to publish as evidence when the target application
    /// mapped or focused one of its own windows, or closed the one holding
    /// the focus.
    pub fn evidence(&self) -> Option<String> {
        let own = self.same_app_window.as_ref();
        Some(match (self.closed_window, self.modal_for) {
            (Some(closed), _) => format!(
                "window {closed}, which held the focus, was closed by the action{}",
                own.map_or_else(String::new, |w| format!("; the focus moved to {w}"))
            ),
            (None, Some(parent)) => format!(
                "the action opened dialog {} over window {parent}, which held the focus; \
                 the dialog now holds it",
                own?
            ),
            (None, None) if own?.focused => {
                format!("the application opened and focused its own window {}", own?)
            }
            (None, None) => format!("the application opened its own window {}", own?),
        })
    }

    /// One sentence for the tool's text content; empty when nothing moved.
    pub fn summary(&self) -> String {
        let changes = self.changes.join(", ");
        let own = self.same_app_window.as_ref().map(|w| w.to_string());
        let window = own.as_deref().unwrap_or("another window");
        let mut s = match self.outcome() {
            Some("user_selection") => " User input changed focus. The selection was left in \
                 place (focus_outcome=user_selection)."
                .to_owned(),
            Some("window_closed") => format!(
                " The window that held the focus ({}) was closed by this action \
                 (focus_outcome=window_closed); the focus moved to {window}.",
                self.closed_window.unwrap_or(0)
            ),
            Some("modal_dialog") => format!(
                " The action opened dialog {window} over the window that held the focus ({}), \
                 and the dialog now holds the focus (focus_outcome=modal_dialog, left in place).",
                self.modal_for.unwrap_or(0)
            ),
            Some("same_app_dialog") => format!(
                " The application opened its own window {window} and it now holds the focus \
                 (focus_outcome=same_app_dialog, left in place); pid-only type_text/press_key \
                 go to that window."
            ),
            Some("grab_held") => format!(
                " The application moved the desktop focus ({changes}) and its open popup holds \
                 the keyboard grab, so it was left in place (focus_outcome=grab_held)."
            ),
            Some("restored") => format!(
                " The application moved the desktop focus ({changes}); it was restored to the \
                 previous window (focus_outcome=restored)."
            ),
            Some(_) => format!(
                " The application moved the desktop focus ({changes}); restoring it did not \
                 hold (focus_outcome=not_restored)."
            ),
            None if own.is_some() => format!(" The application opened its own window {window}."),
            None => String::new(),
        };
        if let Some(pid) = self.grab_held_by {
            s.push_str(&format!(
                " A popup menu is open, so pid {pid} holds a keyboard grab until it closes."
            ));
        }
        s
    }

    /// Whether the handback held. The previous window may have closed or yielded
    /// to a dialog, menu or user selection. Only an unexplained transfer of
    /// focus is a failure.
    fn verify(&self) -> Result<()> {
        let explained = self.restored
            || self.user_selection
            || self.closed_window.is_some()
            || self.modal_for.is_some()
            || self.grab_held_by.is_some();
        ensure!(
            !self.changed || explained,
            "not_restored ({})",
            self.changes.join(", ")
        );
        Ok(())
    }
}

impl std::fmt::Display for SameAppWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} \"{}\"", self.window, self.title)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    /// A desktop of windows as `(id, pid, title)`; the last one is topmost.
    #[derive(Default)]
    struct Desk {
        windows: Vec<(u64, u32, &'static str)>,
        focused: Cell<u64>,
        popups: Vec<(u64, Option<u32>)>,
        dialog_of: Vec<(u64, u64)>,
        own_dialogs: Vec<u64>,
        idle: Option<Duration>,
    }

    impl FocusNative for Desk {
        fn open() -> Result<Self> {
            anyhow::bail!("no desktop")
        }
        fn focused(&self) -> Option<u64> {
            Some(self.focused.get()).filter(|id| *id != 0)
        }
        fn active(&self) -> Option<u64> {
            self.focused()
        }
        fn owner(&self, window: u64) -> Option<u32> {
            self.windows
                .iter()
                .find(|w| w.0 == window)
                .and_then(|w| known(w.1))
        }
        fn popup_pid(&self, popup: u64) -> Option<u32> {
            self.popups.iter().find(|p| p.0 == popup)?.1
        }
        fn viewable(&self, window: u64) -> bool {
            self.windows.iter().any(|w| w.0 == window)
        }
        fn title(&self, window: u64) -> String {
            self.windows
                .iter()
                .find(|w| w.0 == window)
                .map(|w| w.2.to_owned())
                .unwrap_or_default()
        }
        fn idle(&self) -> Option<Duration> {
            self.idle
        }
        fn focused_dialog(&self, prior: u64, focused: Option<u64>) -> Option<u64> {
            focused.filter(|&w| self.dialog_of.contains(&(w, prior)))
        }
        fn own_dialog(&self, _: u32, window: u64) -> bool {
            self.own_dialogs.contains(&window)
        }
        fn modal_of(&self, _: Window, _: Window) -> bool {
            false
        }
    }

    /// The user's window 1 (pid 3) held the focus. `obeys` is whether the
    /// desktop does what a restore asks.
    struct Saved {
        prior: Window,
        known: Vec<u64>,
        captured: Instant,
        obeys: bool,
        record_only: bool,
        asked: RefCell<Vec<bool>>,
    }

    fn saved(pid: u32) -> Saved {
        Saved {
            prior: Window { pid, id: 1 },
            known: vec![1, 2],
            captured: Instant::now(),
            obeys: true,
            record_only: false,
            asked: RefCell::default(),
        }
    }

    impl SavedFocus for Saved {
        type Native = Desk;
        fn prior(&self) -> Window {
            self.prior
        }
        fn captured(&self) -> Instant {
            self.captured
        }
        fn changes(&self, native: &Desk, _: bool) -> Vec<String> {
            (native.focused.get() != self.prior.id)
                .then(|| format!("focus {}->{}", self.prior.id, native.focused.get()))
                .into_iter()
                .collect()
        }
        fn input_moved(&self, native: &Desk) -> bool {
            native.focused.get() != self.prior.id
        }
        fn active_moved(&self, native: &Desk) -> bool {
            self.input_moved(native)
        }
        fn record_only(&self, _: &Desk) -> bool {
            self.record_only
        }
        fn new_windows(&self, native: &Desk) -> Vec<u64> {
            let ids = native.windows.iter().map(|w| w.0);
            ids.filter(|id| !self.known.contains(id)).collect()
        }
        fn new_popups(&self, native: &Desk, _: Option<u32>) -> Vec<u64> {
            native.popups.iter().map(|p| p.0).collect()
        }
        fn reassert(&self, native: &Desk, record_only: bool) -> bool {
            self.asked.borrow_mut().push(record_only);
            if self.obeys {
                native.focused.set(self.prior.id);
            }
            true
        }
    }

    /// The user's window 1 of `user`, the target's window 2 of pid 7, and
    /// the focus on `focused`. Nobody touched the keyboard for a minute.
    fn desk(user: u32, focused: u64) -> Desk {
        Desk {
            windows: vec![(1, user, "User"), (2, 7, "Target")],
            focused: Cell::new(focused),
            idle: Some(Duration::from_secs(60)),
            ..Desk::default()
        }
    }

    fn intrusion(saved: &Saved, desk: &Desk, target: Option<u32>) -> FocusGuardReport {
        restore(saved, desk, target, Owed::Intrusion, None, || true)
    }

    #[test]
    fn focus_that_stayed_is_not_touched() {
        let (saved, desk) = (saved(3), desk(3, 1));
        let report = intrusion(&saved, &desk, Some(7));
        assert_eq!((report.changed, report.outcome()), (false, None));
        assert!(saved.asked.borrow().is_empty());
    }

    #[test]
    fn a_stolen_focus_goes_back_and_a_refused_restore_is_reported() {
        let (mut saved, desk) = (saved(3), desk(3, 2));
        let report = intrusion(&saved, &desk, Some(7));
        assert_eq!(report.outcome(), Some("restored"));
        assert_eq!((desk.focused.get(), saved.asked.borrow().len()), (1, 1));

        desk.focused.set(2);
        saved.obeys = false;
        let report = intrusion(&saved, &desk, Some(7));
        assert_eq!(report.outcome(), Some("not_restored"));
        assert_eq!(
            report.verify().unwrap_err().to_string(),
            "not_restored (focus 1->2)"
        );
    }

    #[test]
    fn a_dialog_of_the_app_the_user_works_in_keeps_the_focus() {
        let (saved, mut desk) = (saved(7), desk(7, 5));
        desk.windows.push((5, 7, "Save As"));
        let report = intrusion(&saved, &desk, Some(7));
        assert_eq!(report.outcome(), Some("same_app_dialog"));
        let window = report.same_app_window.unwrap();
        assert_eq!((window.window, window.title.as_str()), (5, "Save As"));
        // The same window opened unfocused is mentioned, not restored.
        desk.focused.set(1);
        let report = intrusion(&saved, &desk, Some(7));
        assert!(!report.changed && !report.same_app_window.unwrap().focused);
        // A foreground action owes back exactly the focus it borrowed.
        desk.focused.set(5);
        let report = restore(&saved, &desk, Some(7), Owed::Exact, None, || true);
        assert!(report.restored);
        assert_eq!((desk.focused.get(), saved.asked.borrow().len()), (1, 1));
    }

    #[test]
    fn a_closed_prior_a_modal_and_an_open_menu_leave_the_focus_alone() {
        let saved = saved(3);
        let mut closed = desk(3, 2);
        closed.windows.remove(0);
        let report = intrusion(&saved, &closed, Some(7));
        assert_eq!(report.outcome(), Some("window_closed"));
        assert_eq!(report.closed_window, Some(1));
        assert_eq!(report.same_app_window.unwrap().window, 2);

        let mut modal = desk(3, 2);
        modal.dialog_of.push((2, 1));
        let report = intrusion(&saved, &modal, Some(7));
        assert_eq!(
            (report.modal_for, report.outcome()),
            (Some(1), Some("modal_dialog"))
        );

        // Without one target, a dialog the user's own app opened stays too.
        let mut own = desk(3, 2);
        own.own_dialogs.push(2);
        assert_eq!(intrusion(&saved, &own, None).modal_for, Some(1));

        let mut menu = desk(3, 2);
        menu.popups.push((9, None));
        let report = intrusion(&saved, &menu, Some(7));
        assert_eq!(
            (report.grab_held_by, report.outcome()),
            (Some(7), Some("grab_held"))
        );
        assert!(saved.asked.borrow().is_empty());
    }

    #[test]
    fn a_focus_the_user_chose_stays() {
        let saved = saved(3);
        let mut chosen = desk(3, 2);
        chosen.idle = Some(Duration::ZERO);
        let report = intrusion(&saved, &chosen, Some(7));
        assert_eq!(report.outcome(), Some("user_selection"));
        // The last question before the request is the caller's.
        let report = restore(&saved, &desk(3, 2), Some(7), Owed::Intrusion, None, || {
            false
        });
        assert_eq!(report.outcome(), Some("user_selection"));
        assert!(saved.asked.borrow().is_empty());
    }

    #[test]
    fn a_moved_record_alone_is_corrected_even_inside_one_app_or_after_input() {
        let mut saved = saved(7);
        saved.record_only = true;
        let mut desk = desk(7, 2);
        desk.idle = Some(Duration::ZERO);
        assert_eq!(
            intrusion(&saved, &desk, Some(7)).outcome(),
            Some("restored")
        );
        assert_eq!(*saved.asked.borrow(), [true]);
    }

    #[test]
    fn an_unknown_prior_owes_nothing() {
        let mut saved = saved(3);
        saved.prior = Window::default();
        assert_eq!(
            intrusion(&saved, &desk(3, 2), Some(7)),
            FocusGuardReport::default()
        );
        let end = Some(Instant::now() + Duration::from_secs(5));
        assert_eq!(
            restore_if_changed(&saved, None, end),
            FocusGuardReport::default()
        );
        assert!(saved.asked.borrow().is_empty());
    }

    #[test]
    fn a_failed_delivery_still_restores_the_focus_and_returns_its_error() {
        let restored = Cell::new(false);
        let result: Result<((), ())> = restore_after(
            || anyhow::bail!("the combo box popup listed no options"),
            || restored.set(true),
        );
        assert!(restored.get(), "the focus was not restored after an error");
        assert_eq!(
            result.unwrap_err().to_string(),
            "the combo box popup listed no options"
        );
    }

    #[test]
    fn a_successful_delivery_restores_once_and_returns_the_report() {
        let restores = Cell::new(0);
        let (value, report) = restore_after(
            || Ok(7),
            || {
                restores.set(restores.get() + 1);
                "report"
            },
        )
        .unwrap();
        assert_eq!((value, report, restores.get()), (7, "report", 1));
    }

    #[test]
    fn restore_and_settle_budgets_bound_the_guard_under_1500ms() {
        assert!(MAPPING_GUARD + RESTORE_LIMIT <= Duration::from_millis(1500));
    }

    #[test]
    fn user_input_takes_precedence_over_compensation() {
        let ms = Duration::from_millis;
        assert!(user_activity_after_input(true, ms(80), Some(ms(1))));
        assert!(user_activity_after_input(false, ms(80), Some(ms(1))));
        assert!(!user_activity_after_input(false, ms(80), Some(ms(78))));
        assert!(!user_activity_after_input(true, ms(80), Some(ms(190))));
        assert!(user_activity_after_input(true, ms(80), None));
    }

    #[test]
    fn a_closed_prior_hands_back_without_a_wait() {
        assert_eq!(
            handback_wait(Release::Interrupted, true, true),
            Duration::ZERO
        );
        assert_eq!(
            handback_wait(Release::Interrupted, true, false),
            Duration::ZERO
        );
        assert_eq!(handback_wait(Release::Request, true, true), Duration::ZERO);
        assert_eq!(
            handback_wait(Release::Interrupted, false, false),
            MENU_GUARD
        );
        assert_eq!(handback_wait(Release::Request, false, true), RESTORE_LIMIT);
        assert_eq!(
            handback_wait(Release::LateReaction, false, true),
            RESTORE_LIMIT
        );
        assert_eq!(
            handback_wait(Release::Request, false, false),
            Duration::ZERO
        );
    }

    /// The focus moved from window 1 of `previous` to window 2 of `new`, where
    /// zero is an unknown owner, in answer to a background action on `target`.
    fn moved(target: Option<u32>, previous: u32, new: u32, change: impl Fn(&mut Desk)) -> String {
        let mut desk = desk(previous, 2);
        desk.windows[1].1 = new;
        change(&mut desk);
        let report = intrusion(&saved(previous), &desk, target);
        report.outcome().expect("the focus moved").to_owned()
    }

    fn quiet(_: &mut Desk) {}

    fn grab(desk: &mut Desk) {
        desk.popups.push((9, Some(50)));
    }

    fn close_prior(desk: &mut Desk) {
        desk.windows.remove(0);
    }

    #[test]
    fn a_third_apps_takeover_goes_back_unless_the_prior_closed() {
        assert_eq!(handback_wait(Release::Interrupted, false, true), MENU_GUARD);
        assert_eq!(moved(Some(7), 7, 3, quiet), "restored");
        assert_eq!(moved(Some(7), 7, 3, close_prior), "window_closed");
    }

    #[test]
    fn same_app_rule_only_when_the_target_owned_the_focus_before_and_after() {
        assert_eq!(moved(Some(7), 7, 7, quiet), "same_app_dialog");
        assert_eq!(moved(Some(7), 7, 7, grab), "same_app_dialog");
        let closed = |desk: &mut Desk| {
            grab(desk);
            close_prior(desk);
        };
        assert_eq!(moved(Some(7), 7, 7, closed), "window_closed");
        for (target, previous, new) in [
            (Some(7), 3, 7),
            (Some(7), 7, 3),
            (Some(7), 0, 7),
            (Some(7), 7, 0),
            (None, 7, 7),
        ] {
            assert_eq!(moved(target, previous, new, quiet), "restored");
            assert_eq!(moved(target, previous, new, grab), "grab_held");
        }
    }

    #[test]
    fn a_modal_of_the_prior_window_is_left_whoever_owns_it() {
        let modal = |desk: &mut Desk| desk.dialog_of.push((2, 1));
        for (target, previous, new) in [(Some(7), 7, 7), (Some(7), 3, 3), (None, 0, 0)] {
            assert_eq!(moved(target, previous, new, modal), "modal_dialog");
        }
        let with_menu = |desk: &mut Desk| {
            modal(desk);
            grab(desk);
        };
        assert_eq!(moved(Some(7), 7, 7, with_menu), "modal_dialog");
        let closed = |desk: &mut Desk| {
            modal(desk);
            close_prior(desk);
        };
        assert_eq!(moved(None, 0, 0, closed), "window_closed");
    }

    #[test]
    fn report_json_and_summary_name_what_moved() {
        let report = FocusGuardReport {
            changed: true,
            restored: true,
            changes: vec!["focus 0x1->0x2".into()],
            grab_held_by: Some(42),
            ..Default::default()
        };
        let json = report.to_json();
        assert_eq!(json["focus_changed"], true);
        assert_eq!(json["focus_restored"], true);
        assert_eq!(json["focus_outcome"], "restored");
        assert_eq!(json["grab_held_by"], 42);
        assert_eq!(json["focus_changes"][0], "focus 0x1->0x2");
        assert!(report.evidence().is_none());
        let summary = report.summary();
        assert!(summary.contains("restored"), "{summary}");
        assert!(summary.contains("pid 42"), "{summary}");
    }

    #[test]
    fn quiet_report_is_silent() {
        let report = FocusGuardReport::default();
        assert_eq!(report.summary(), "");
        let json = report.to_json();
        assert_eq!(json["focus_changed"], false);
        assert!(json.get("focus_outcome").is_none());
        assert!(json.get("grab_held_by").is_none());
        assert!(json.get("focus_changes").is_none());
    }

    #[test]
    fn same_app_dialog_is_reported_not_restored() {
        let report = FocusGuardReport {
            changed: true,
            changes: vec!["active 0x1->0x2".into()],
            same_app_window: Some(SameAppWindow {
                window: 2,
                title: "Brightness-Contrast".into(),
                focused: true,
            }),
            ..Default::default()
        };
        let json = report.to_json();
        assert_eq!(json["focus_outcome"], "same_app_dialog");
        assert_eq!(json["app_window_opened"]["window_id"], 2);
        assert_eq!(json["app_window_opened"]["focused"], true);
        let evidence = report.evidence().expect("window_change evidence");
        assert!(evidence.contains("Brightness-Contrast"));
        let summary = report.summary();
        assert!(summary.contains("same_app_dialog"), "{summary}");
        assert!(summary.contains("Brightness-Contrast"), "{summary}");
        assert!(!summary.contains("restored"), "{summary}");
    }

    #[test]
    fn mapped_but_unfocused_own_window_is_mentioned_without_a_focus_outcome() {
        let report = FocusGuardReport {
            same_app_window: Some(SameAppWindow {
                window: 9,
                title: "Format Cells".into(),
                focused: false,
            }),
            ..FocusGuardReport::default()
        };
        assert!(report.outcome().is_none());
        assert!(report.summary().contains("Format Cells"));
        assert!(report.evidence().is_some());
    }

    #[test]
    fn a_closed_focus_holder_is_window_closed_evidence_not_a_failed_restore() {
        let report = FocusGuardReport {
            changed: true,
            restored: false,
            changes: vec!["focus 0x2->0x1".into()],
            closed_window: Some(2),
            same_app_window: Some(SameAppWindow {
                window: 1,
                title: "GNU Image Manipulation Program".into(),
                focused: true,
            }),
            ..FocusGuardReport::default()
        };
        assert_eq!(report.outcome(), Some("window_closed"));
        assert_eq!(report.to_json()["focus_outcome"], "window_closed");
        assert_eq!(report.to_json()["focus_window_closed"], 2);
        let evidence = report.evidence().unwrap();
        assert!(evidence.contains("closed"));
        assert!(report.summary().contains("window_closed"));
        assert!(!report.summary().contains("not_restored"));
    }

    #[test]
    fn a_modal_over_the_prior_window_is_modal_dialog_not_a_failed_restore() {
        let report = FocusGuardReport {
            changed: true,
            restored: false,
            changes: vec!["active 0x1->0x2".into()],
            modal_for: Some(1),
            same_app_window: Some(SameAppWindow {
                window: 2,
                title: "Confirm".into(),
                focused: true,
            }),
            ..FocusGuardReport::default()
        };
        assert_eq!(report.outcome(), Some("modal_dialog"));
        let json = report.to_json();
        assert_eq!(json["focus_outcome"], "modal_dialog");
        assert_eq!(json["focus_modal_for"], 1);
        let evidence = report.evidence().unwrap();
        assert!(evidence.contains("Confirm"));
        let summary = report.summary();
        assert!(summary.contains("modal_dialog"), "{summary}");
        assert!(!summary.contains("not_restored"), "{summary}");
    }

    #[test]
    fn a_popup_grab_is_reported_instead_of_a_failed_restore() {
        let report = FocusGuardReport {
            changed: true,
            changes: vec!["active 0x1->0x2".into()],
            grab_held_by: Some(77),
            ..Default::default()
        };
        assert_eq!(report.outcome(), Some("grab_held"));
        assert_eq!(report.to_json()["focus_outcome"], "grab_held");
        let summary = report.summary();
        assert!(summary.contains("focus_outcome=grab_held"), "{summary}");
        assert!(
            summary.contains("pid 77 holds a keyboard grab"),
            "{summary}"
        );
    }

    #[test]
    fn a_dialog_opened_over_the_prior_window_is_not_a_failed_restore() {
        let moved = FocusGuardReport {
            changed: true,
            changes: vec!["active 0x1->0x2".into()],
            ..FocusGuardReport::default()
        };
        assert_eq!(
            moved.verify().unwrap_err().to_string(),
            "not_restored (active 0x1->0x2)"
        );
        let modal = FocusGuardReport {
            modal_for: Some(1),
            ..moved.clone()
        };
        assert!(modal.verify().is_ok());
        let restored = FocusGuardReport {
            restored: true,
            ..moved
        };
        assert!(restored.verify().is_ok());
    }
}

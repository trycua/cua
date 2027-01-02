// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The front for one action. Core takes it once and gives it back; what the
//! action opened is read after that.

use super::{
    cover, front,
    menu::MenuHold,
    text::{is_browser_pid, SELECTED_RANGE},
};
use crate::{
    apps,
    ax::{
        bindings::{
            ax_get_window_id, copy_bool_attr, copy_element_attr, copy_range_attr, set_range_attr,
            Ax,
        },
        exact_target::focused_element_in_window,
    },
    input::{
        ax_actions,
        skylight::{self, ForegroundHold, ForegroundTarget},
    },
    key_focus_guard::KEY_FOCUS,
    window_change_detector::{Snapshot, WindowChangeDetector},
    windows::OnScreenWindows,
};
use cua_driver_core::{
    desktop_state::{DesktopMode, Dispatch, Window},
    os::{AfterRelease, Refusal, RefusalCode},
    security_prompt::PromptInput,
};
use std::{
    cell::Cell,
    time::{Duration, Instant},
};

/// What an action takes to the front.
pub(crate) enum Front {
    /// The real pointer moves over a window that stays where it is.
    Pointer,
    /// One exact window comes forward.
    Window {
        target: ForegroundTarget,
        /// Another app that comes forward meanwhile is sent back.
        undo_others: bool,
        /// The window list, when it was just read.
        windows: OnScreenWindows,
    },
    /// One exact window comes forward to be typed into.
    Typing {
        target: ForegroundTarget,
        /// The text goes to the field that has the focus now.
        keep_field: bool,
    },
    /// One exact window becomes its app's menu context.
    Menu { pid: i32, window: u32 },
}

/// Dropping it hands the user's window back.
#[derive(Default)]
pub(crate) struct Guard {
    // Given back in this order.
    hold: Option<ForegroundHold>,
    browser: Option<BrowserActivation>,
    menu: Option<MenuHold>,
    /// How long the first responder may lag foreground activation.
    fronting: Option<Duration>,
    before: Cell<Option<Snapshot>>,
    // Dropped last, after `hold`, `browser`, and `menu` release the foreground.
    _invalidate: Option<crate::windows::InvalidateWindowCacheGuard>,
}

pub(crate) fn acquire(front: Front) -> Result<Guard, Refusal> {
    let invalidate = crate::windows::InvalidateWindowCacheGuard::on_drop();
    let (target, undo_others, mut windows, typing) = match front {
        Front::Pointer => {
            return Ok(Guard {
                _invalidate: Some(invalidate),
                ..Guard::default()
            });
        }
        Front::Menu { pid, window } => {
            return Ok(Guard {
                menu: Some(MenuHold::acquire(pid, window)?),
                _invalidate: Some(invalidate),
                ..Guard::default()
            });
        }
        Front::Window {
            target,
            undo_others,
            windows,
        } => (target, undo_others, windows, None),
        Front::Typing { target, keep_field } => {
            (target, true, OnScreenWindows::default(), Some(keep_field))
        }
    };
    let (pid, window) = (target.pid, target.window);
    let prior = KEY_FOCUS.prior();
    let before = if undo_others {
        WindowChangeDetector::snapshot_with_windows(prior, &mut windows)
    } else {
        WindowChangeDetector::snapshot_without_suppression_with_windows(prior, &mut windows)
    };
    let fronting = typing.map(|_| {
        ax_actions::watch_window(pid, window);
        typing_budget(pid, apps::frontmost_pid())
    });
    let shared = Dispatch::current().shares_foreground(Window {
        pid: pid as u32,
        id: window.into(),
    });
    let browser = typing
        .filter(|_| !target.hid && is_browser_pid(pid))
        .map(|keep_field| BrowserActivation::enter(pid, window, keep_field, shared));
    let activate = (shared && browser.is_some()).then_some(BrowserActivation::activate as fn(_, _));
    let hold = ForegroundHold::acquire(target, activate)
        .map_err(|error| unavailable(error).target(pid as u32, u64::from(window)))?;
    Ok(Guard {
        hold: Some(hold),
        browser,
        fronting,
        before: Cell::new(Some(before)),
        _invalidate: Some(invalidate),
        ..Guard::default()
    })
}

fn typing_budget(pid: i32, front: Option<i32>) -> Duration {
    Duration::from_millis(if front == Some(pid) { 20 } else { 200 })
}

/// A key window alone can precede the renderer's focus. Require a focused
/// responder in this exact window, and the named field when there is one.
fn typing_focus(pid: i32, window: u32, field: Option<&Ax>, until: Instant) -> Option<Ax> {
    let app = Ax::app(pid)?;
    if !app.read_until(until, |app| unsafe { copy_bool_attr(app, "AXFrontmost") })? {
        return None;
    }
    let focused = app.read_until(until, |app| unsafe {
        copy_element_attr(app, "AXFocusedUIElement")
    })?;
    if field.is_some_and(|field| field != &focused)
        || !focused.read_until(until, |el| unsafe { copy_bool_attr(el, "AXFocused") })?
    {
        return None;
    }
    let owner = focused.read_until(until, |el| unsafe { copy_element_attr(el, "AXWindow") })?;
    (owner.read_until(until, |win| unsafe { ax_get_window_id(win) })? == window).then_some(focused)
}

/// Each read crosses the app's main thread. A notice only wakes this check.
fn wait_for_responder<T: PartialEq>(
    cap: Duration,
    mut read: impl FnMut(Instant) -> Option<T>,
) -> bool {
    let until = cua_driver_core::desktop_state::Dispatch::current().limit(Instant::now() + cap);
    ax_actions::wait_for_ax(until, || {
        let first = read(until)?;
        (read(until).as_ref() == Some(&first)).then_some(())
    })
    .is_some()
}

/// The refusal in `error`, or that the front could not be used. No input
/// reached another window.
pub(crate) fn unavailable(error: anyhow::Error) -> Refusal {
    error.downcast().unwrap_or_else(|error| {
        Refusal::new(
            RefusalCode::ForegroundUnavailable,
            format!("real input was not possible: {error}"),
        )
    })
}

impl Guard {
    /// Prove once more that the window has the focus, and run `action`.
    pub(crate) fn send<T>(&self, action: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
        match &self.hold {
            Some(hold) => hold.send(action),
            None => action(),
        }
    }

    /// Wait until a real press at `point` reaches the window that came forward,
    /// before any pointer moves. Call it outside [`Self::send`], whose proof of
    /// the focus must follow the wait.
    pub(crate) fn await_reachable(
        &self,
        prompt: PromptInput,
        point: (f64, f64),
    ) -> Result<(), Refusal> {
        match &self.hold {
            Some(hold) => cover::await_reachable(prompt, hold.window(), point, || hold.raise()),
            None => Ok(()),
        }
    }

    /// The same proof with no wait, right before the press.
    pub(crate) fn prove_reachable(&self, point: (f64, f64)) -> anyhow::Result<()> {
        if let Some(hold) = &self.hold {
            cover::refuse_unreachable(hold.window(), point)?;
        }
        Ok(())
    }

    /// Whether the window did come forward. Otherwise the input is addressed
    /// to its process.
    pub(crate) fn assisted(&self) -> bool {
        self.hold.as_ref().is_some_and(ForegroundHold::assisted)
    }

    /// Whether this is a browser, whose field took the focus back.
    pub(super) fn refocus_field(&self) -> bool {
        if let Some(browser) = &self.browser {
            browser.refocus_field();
        }
        self.browser.is_some()
    }

    /// An unobservable responder gets the previous maximum grace period.
    /// The final focus check and guarded send still decide delivery.
    pub(super) fn settle(&self, pid: i32, window: u32, field: Option<&Ax>) {
        if let Some(cap) = self.fronting {
            wait_for_responder(cap, |until| typing_focus(pid, window, field, until));
        }
    }

    /// The menu command went out: its window stays key within the app.
    pub(super) fn menu_dispatched(&self) {
        if let Some(menu) = &self.menu {
            menu.dispatched.set(true);
        }
    }
}

impl Guard {
    pub(crate) fn after(&self) -> AfterRelease {
        let before = self.before.take();
        Box::new(|sent| {
            let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
            let Some(before) = before else {
                return sent;
            };
            apps::invalidate_frontmost_pid_cache();
            before.detect().after(sent)
        })
    }
}

/// A browser activated for typing into the field that had the focus; drop hands the activation
/// back. With a SkyLight front alone the omnibox's suggestions window hands the front back
/// mid-string, and a Cocoa activation re-installs the page as first responder, so the field and its
/// selection are restored.
struct BrowserActivation {
    previous_pid: Option<i32>,
    field: Option<Ax>,
    selection: Option<(isize, isize)>,
}

impl BrowserActivation {
    fn enter(pid: i32, window_id: u32, keep_focused_field: bool, shared: bool) -> Self {
        let field = keep_focused_field
            .then(|| focused_element_in_window(pid, window_id))
            .flatten();
        let selection = field
            .as_ref()
            .and_then(|field| unsafe { copy_range_attr(**field, SELECTED_RANGE) });
        // In a batch the request must save the original front *before*
        // Cocoa activation. Only the field selection belongs to this step.
        let activation = Self {
            previous_pid: if shared {
                None
            } else {
                KEY_FOCUS.prior().filter(|previous| *previous != pid)
            },
            field,
            selection,
        };
        if !shared && !DesktopMode::foreground() {
            Self::activate(pid, window_id);
        }
        activation
    }

    fn activate(pid: i32, window_id: u32) {
        let already_front = skylight::front_process_matches(pid, window_id) == Some(true)
            && crate::ax::bindings::focused_window_id_of_pid(pid)
                .is_some_and(|window| window.own == window_id);
        let confirmed = front::borrow(pid, window_id);
        await_front_settled(pid, window_id, front_hold(already_front, confirmed));
    }

    fn refocus_field(&self) {
        let Some(field) = &self.field else { return };
        let _ = ax_actions::focus_element(**field as usize);
        if let Some((location, length)) = self.selection {
            unsafe { set_range_attr(**field, SELECTED_RANGE, location, length) };
        }
    }
}

impl Drop for BrowserActivation {
    fn drop(&mut self) {
        if let Some(previous_pid) = self.previous_pid {
            front::give_back(previous_pid);
        }
    }
}

/// Wait until WindowServer kept `window_id`'s process in front for `stable`.
fn await_front_settled(pid: i32, window_id: u32, stable: Duration) {
    // The app announces its activation before the previous one can take the
    // front back, so a notice only wakes the read and never shortens the hold.
    ax_actions::wait_for_focus(FRONT_SETTLE_TIMEOUT, stable, None, || {
        skylight::front_process_matches(pid, window_id) == Some(true)
    });
}

/// How long the front must hold after an activation: not at all when it was in front before,
/// briefly when `bring_to_front` already confirmed it.
fn front_hold(already_front: bool, confirmed: bool) -> Duration {
    Duration::from_millis(match (already_front, confirmed) {
        (true, true) => 0,
        (false, true) => 100,
        (_, false) => 250,
    })
}

const FRONT_SETTLE_TIMEOUT: Duration = Duration::from_millis(1500);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_confirmed_activation_shortens_the_front_hold() {
        assert_eq!(front_hold(true, true), Duration::ZERO);
        let activated = front_hold(false, true);
        assert!(!activated.is_zero());
        for already_front in [true, false] {
            assert!(front_hold(already_front, false) > activated);
        }
    }

    #[test]
    fn an_app_in_front_already_needs_only_a_short_settle() {
        let settle = |front| typing_budget(42, front);
        assert!(settle(Some(42)) < settle(Some(7)));
        assert_eq!(settle(None), settle(Some(7)));
    }

    #[test]
    fn typing_can_start_on_two_matching_reads_even_without_an_activation_notice() {
        let mut reads = [Some(7), Some(8), Some(8), Some(8)].into_iter();
        assert!(wait_for_responder(Duration::from_secs(1), |_| reads
            .next()
            .unwrap()));
        assert_eq!(reads.len(), 0);
        assert!(!wait_for_responder(Duration::ZERO, |_| None::<u32>));
    }

    /// Refuse the exact closed window before a caller can send input.
    #[test]
    fn nothing_is_fronted_for_a_closed_window() {
        let pid = std::process::id() as i32;
        let front = Front::Window {
            target: ForegroundTarget::hid(pid, 0),
            undo_others: false,
            windows: OnScreenWindows::default(),
        };
        let refused = acquire(front).err().expect("window 0 does not exist");
        assert!(refused.is(RefusalCode::WindowNotFound), "{refused}");
        assert_eq!(refused.fault().unwrap().target, (Some(pid as u32), Some(0)));
    }
}

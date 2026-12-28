// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The front for one action. Core takes it once and gives it back; what the
//! action opened is read after that.

use super::{
    front,
    menu::MenuHold,
    text::{is_browser_pid, SELECTED_RANGE},
};
use crate::{
    apps,
    ax::{
        bindings::{copy_range_attr, set_range_attr, Ax},
        exact_target::focused_element_in_window,
    },
    events::{AxSignal, AxWait},
    input::{
        ax_actions,
        skylight::{self, ForegroundHold, ForegroundTarget},
    },
    key_focus_guard::KEY_FOCUS,
    window_change_detector::{Snapshot, WindowChangeDetector},
    windows::OnScreenWindows,
};
use cua_driver_core::{
    desktop_state::DesktopMode,
    os_backend::{AfterRelease, Foreground, Refusal, RefusalCode},
};
use std::{cell::Cell, thread::sleep, time::Duration};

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
    /// Armed before the window came forward, and how long that may take.
    fronting: Option<(AxWait<'static>, Duration)>,
    before: Cell<Option<Snapshot>>,
}

pub(crate) fn acquire(front: Front) -> Result<Guard, Refusal> {
    acquire_with(
        front,
        skylight::check_assist_owner,
        is_browser_pid,
        BrowserActivation::enter,
        ForegroundHold::acquire,
    )
}

fn acquire_with(
    front: Front,
    check_owner: impl FnOnce(i32, u32) -> Result<bool, Refusal>,
    is_browser: impl FnOnce(i32) -> bool,
    enter_browser: impl FnOnce(i32, u32, bool, Option<bool>) -> BrowserActivation,
    acquire_hold: impl FnOnce(ForegroundTarget) -> anyhow::Result<ForegroundHold>,
) -> Result<Guard, Refusal> {
    let (target, undo_others, mut windows, typing) = match front {
        Front::Pointer => return Ok(Guard::default()),
        Front::Menu { pid, window } => {
            return Ok(Guard {
                menu: Some(MenuHold::acquire(pid, window)?),
                ..Guard::default()
            })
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
    let fronting = typing.map(|_| await_typing(pid, apps::frontmost_pid()));
    let browser = match typing.filter(|_| !target.hid && is_browser(pid)) {
        Some(keep_field) => {
            // The browser comes forward before the hold proves the owner,
            // unless the desktop is the agent's.
            let in_front = (!DesktopMode::foreground())
                .then(|| check_owner(pid, window))
                .transpose()?;
            Some(enter_browser(pid, window, keep_field, in_front))
        }
        None => None,
    };
    let hold = acquire_hold(target)
        .map_err(|error| unavailable(error).target(pid as u32, u64::from(window)))?;
    Ok(Guard {
        hold: Some(hold),
        browser,
        fronting,
        before: Cell::new(Some(before)),
        ..Guard::default()
    })
}

/// An app that is in front already announces only the focus, and gets a short
/// settle; one that is not needs its first responder installed again.
fn await_typing(pid: i32, front: Option<i32>) -> (AxWait<'static>, Duration) {
    if front == Some(pid) {
        let wait = AxWait::arm(pid, &[AxSignal::FocusedElement]);
        (wait, Duration::from_millis(20))
    } else {
        let wait = AxWait::arm(pid, &[AxSignal::Activated]);
        (wait, Duration::from_millis(200))
    }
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

    /// Until the app takes keys: as soon as it is `ready`, when it can say so.
    pub(super) fn settle(&self, ready: Option<&dyn Fn() -> bool>) {
        match (&self.fronting, ready) {
            (Some((wait, settle)), Some(ready)) => {
                wait.until_held(*settle, *settle, ready);
            }
            (Some((_, settle)), None) => sleep(*settle),
            (None, _) => {}
        }
    }

    /// The menu command went out: its window stays key within the app.
    pub(super) fn menu_dispatched(&self) {
        if let Some(menu) = &self.menu {
            menu.dispatched.set(true);
        }
    }
}

impl Foreground for Guard {
    fn after(&self) -> AfterRelease {
        let before = self.before.take();
        Box::new(|sent| {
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
    /// `in_front`: whether the browser is in front already; `None` leaves the
    /// front to the hold.
    fn enter(pid: i32, window_id: u32, keep_focused_field: bool, in_front: Option<bool>) -> Self {
        let field = keep_focused_field
            .then(|| focused_element_in_window(pid, window_id))
            .flatten();
        let selection = field
            .as_ref()
            .and_then(|field| unsafe { copy_range_attr(**field, SELECTED_RANGE) });
        let activation = Self {
            previous_pid: KEY_FOCUS.prior().filter(|previous| *previous != pid),
            field,
            selection,
        };
        if let Some(in_front) = in_front {
            let already_front = in_front
                && crate::ax::bindings::focused_window_id_of_pid(pid)
                    .is_some_and(|window| window.own == window_id);
            let confirmed = front::borrow(pid, window_id);
            await_front_settled(pid, window_id, front_hold(already_front, confirmed));
        }
        activation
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
    let signals = &[
        AxSignal::Activated,
        AxSignal::Deactivated,
        AxSignal::KeyWindow,
    ];
    AxWait::arm(pid, signals).until_unbroken(FRONT_SETTLE_TIMEOUT, stable, || {
        (skylight::front_process_matches(pid, window_id) == Some(true)).then_some(())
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
        let settle = |front| await_typing(42, front).1;
        assert!(settle(Some(42)) < settle(Some(7)));
        assert_eq!(settle(None), settle(Some(7)));
    }

    /// A closed window fails at once, whatever would have been sent.
    #[test]
    fn nothing_is_fronted_for_a_closed_window() {
        let pid = std::process::id() as i32;
        for front in [
            Front::Window {
                target: ForegroundTarget::hid(pid, 0),
                undo_others: false,
                windows: OnScreenWindows::default(),
            },
            Front::Window {
                target: ForegroundTarget::assist(pid, 0),
                undo_others: false,
                windows: OnScreenWindows::default(),
            },
            Front::Typing {
                target: ForegroundTarget::assist(pid, 0),
                keep_field: true,
            },
        ] {
            let started = std::time::Instant::now();
            let refused = acquire(front).err().expect("window 0 does not exist");
            assert!(started.elapsed() < Duration::from_millis(200));
            assert!(refused.is(RefusalCode::WindowNotFound), "{refused}");
            assert_eq!(refused.fault().unwrap().target, (Some(pid as u32), Some(0)));
        }
    }

    #[test]
    fn browser_activation_is_skipped_for_closed_or_foreign_window() {
        use crate::windows::WindowOwner;

        for (owner, expected) in [
            (WindowOwner::Unknown, RefusalCode::WindowNotFound),
            (
                WindowOwner::ForeignPid {
                    owner_pid: 99,
                    owner_app_name: "OtherApp".into(),
                },
                RefusalCode::WindowPidMismatch,
            ),
        ] {
            let front = Front::Typing {
                target: ForegroundTarget::assist(42, 122),
                keep_field: true,
            };
            let refused = acquire_with(
                front,
                |pid, wid| {
                    skylight::check_window_owner_from(pid, wid, owner.clone()).map(|()| false)
                },
                |_| true,
                |_, _, _, _| panic!("browser must not be activated for an unowned window"),
                |_| panic!("foreground hold must not run after owner refusal"),
            )
            .err()
            .expect("unowned browser window must be refused");
            assert!(refused.is(expected), "{refused}");
            assert_eq!(refused.fault().unwrap().target, (Some(42), Some(122)));
        }
    }
}

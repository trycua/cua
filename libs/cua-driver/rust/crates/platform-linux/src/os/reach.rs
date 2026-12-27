// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Whether input can reach a window that does not have the focus, before
//! anything is sent to it.

use crate::{
    input::{
        self,
        delivery::{no_background_route, BackgroundUnavailable, DeliveryMode},
    },
    toolkit,
    wayland::{self, agent_seat, is_inject_mode, is_wayland},
};
use cua_driver_core::{
    background_input::Aimed,
    desktop_state::spawn_blocking,
    os_backend::{Refusal, RefusalCode},
};
use std::time::Duration;

/// How this session aims background pointer events.
fn pointer() -> Aimed {
    if is_inject_mode() || input::real_pointer_input_available() {
        Aimed::OwnDevice
    } else {
        Aimed::Posted
    }
}

/// How this session aims background keys.
fn keyboard() -> Aimed {
    if is_inject_mode() || input::real_keyboard_input_available() {
        Aimed::OwnDevice
    } else {
        Aimed::Posted
    }
}

fn admit(
    delivery: DeliveryMode,
    aimed: Aimed,
    ignored: impl FnOnce() -> bool,
    why: BackgroundUnavailable,
) -> Result<(), Refusal> {
    if delivery.is_foreground() || aimed.reaches(ignored) {
        return Ok(());
    }
    Err(why.refusal())
}

/// Chromium's X11 renderer drops synthetic input sent to an unfocused
/// toplevel, keys and pointer alike. It is an XInput2 client: real events from
/// the agent's own master devices reach it like the private compositor's do.
/// A plain left click still reaches it through AT-SPI.
pub(crate) fn admit_chromium(pid: u32, delivery: DeliveryMode) -> Result<(), Refusal> {
    let ignored = || toolkit::is_chromium_embedder(pid);
    let why = BackgroundUnavailable::ChromiumInput;
    admit(delivery, pointer(), ignored, why)
}

pub(crate) fn admit_webkit_pointer(pid: u32, delivery: DeliveryMode) -> Result<(), Refusal> {
    let ignored = || toolkit::is_webkitgtk_embedder(pid);
    let why = BackgroundUnavailable::WebKitSyntheticInput;
    admit(delivery, pointer(), ignored, why)
}

/// WebKitGTK takes keys only in the focused window, even from the agent's own
/// keyboard.
pub(crate) fn admit_webkit_keys(pid: u32, delivery: DeliveryMode) -> Result<(), Refusal> {
    let aimed = if is_inject_mode() {
        Aimed::OwnDevice
    } else {
        Aimed::Posted
    };
    let ignored = || toolkit::is_webkitgtk_embedder(pid);
    let why = BackgroundUnavailable::FocusedInputOnly;
    admit(delivery, aimed, ignored, why)
}

pub(crate) fn admit_gtk_keys(pid: u32, delivery: DeliveryMode) -> Result<(), Refusal> {
    if delivery.is_foreground() || keyboard().reaches(|| toolkit::is_gtk_process(pid)) {
        return Ok(());
    }
    Err(no_background_keyboard())
}

/// Background pointer input (wheel, right / double click, drag) to a toolkit
/// that discards synthetic `XSendEvent` pointer events (GTK, Qt, LibreOffice
/// VCL) needs the agent's own XI2 master pointer. When this X server cannot
/// hot-add it (Xvfb, Xtigervnc, no writable `/dev/uinput`), the only route
/// left would report success while the toolkit drops the event, so refuse.
/// Qt is the case trycua/cua#7369 caught: with XI 2.1 it reads the wheel only
/// from XI2 scroll valuators and ignores core Button4/5 entirely.
pub(crate) fn admit_synthetic_pointer(pid: u32, delivery: DeliveryMode) -> Result<(), Refusal> {
    let ignored = || toolkit::synthetic_pointer_is_dropped(pid);
    let why = BackgroundUnavailable::SyntheticPointerDropped;
    admit(delivery, pointer(), ignored, why)
}

/// Native Wayland sends to the compositor's focus. `injects` says whether the
/// nested compositor's socket can carry this request without it.
pub(crate) fn admit_wayland_focus(delivery: DeliveryMode, injects: bool) -> Result<(), Refusal> {
    let aimed = if is_wayland() && !(injects && is_inject_mode()) {
        Aimed::Focused
    } else {
        Aimed::OwnDevice
    };
    let why = BackgroundUnavailable::FocusedInputOnly;
    admit(delivery, aimed, || false, why)
}

/// Qt matches `QShortcut` / `QAction` shortcuts only in its active window
/// (`Qt::WindowShortcut` checks `QApplication::activeWindow()`). Synthetic
/// `XSendEvent` keys reach an inactive Qt window and fire nothing, so on a
/// host without the agent's own XI2 master keyboard (Xvfb, Xtigervnc, no
/// writable `/dev/uinput`) a background chord to an inactive Qt window
/// answered "Pressed" while nothing happened (trycua/cua#7370). The agent
/// keyboard's focus does make Qt run the shortcut, so that route is kept.
pub(crate) fn admit_qt_shortcut(
    pid: u32,
    xid: u64,
    modifiers: &[String],
    delivery: DeliveryMode,
) -> Result<(), Refusal> {
    let ignored = || qt_shortcut_is_lost(pid, xid, modifiers);
    let why = BackgroundUnavailable::QtInactiveWindowShortcut;
    admit(delivery, keyboard(), ignored, why)
}

/// Whether a synthetic chord to the window would fire no Qt shortcut.
pub(crate) fn qt_shortcut_is_lost(pid: u32, xid: u64, modifiers: &[String]) -> bool {
    !is_wayland()
        && is_shortcut(modifiers)
        && toolkit::is_qt_process(pid)
        && crate::x11::active_window() != Some(xid)
}

/// Shift alone only changes the character, so it makes no shortcut.
fn is_shortcut(modifiers: &[String]) -> bool {
    let mut modifiers = modifiers.iter();
    modifiers.any(|key| is_modifier(key) && !key.eq_ignore_ascii_case("shift"))
}

pub(crate) fn is_modifier(key: &str) -> bool {
    matches!(
        key.to_lowercase().as_str(),
        "ctrl"
            | "control"
            | "shift"
            | "alt"
            | "super"
            | "meta"
            | "cmd"
            | "command"
            | "win"
            | "windows"
    )
}

/// The refusal of background keys that no route can carry, with what the
/// host can set up to get one.
pub(crate) fn no_background_keyboard() -> Refusal {
    let mut detail = "background keys reach this app only from the agent's own keyboard".to_owned();
    if !is_wayland() {
        if !input::uinput_accessible() {
            detail += "; the driver can't write to /dev/uinput";
        }
        // It blocks on the session bus, which an async worker must not.
        let bus = std::thread::spawn(crate::health_report::probe_a11y_bus);
        if !bus.join().unwrap_or(false) {
            detail += "; the accessibility bus is not running";
        }
    }
    let foreground = agent_seat::foreground_input_available();
    no_background_route("focused_input_only", detail, foreground)
}

/// How long a key waits for the app's last element action to return. Most
/// actions return in milliseconds; one still running is almost always a
/// modal dialog the toolkit runs inside the accessibility call.
pub(crate) const ACTION_RETURN_WAIT: Duration = Duration::from_millis(400);

/// How long asking the desktop who takes the keys may hold a call.
const OWNER_WAIT: Duration = Duration::from_secs(1);

async fn owner(ask: impl FnOnce() -> Option<u32> + Send + 'static) -> Option<u32> {
    let asked = tokio::time::timeout(OWNER_WAIT, spawn_blocking(ask)).await;
    asked.ok()?.ok()?
}

/// Refuse keyboard input to an app that is still running an element action.
/// GTK 3 runs a dialog opened that way inside the accessibility call, and the
/// first key event it gets deadlocks the app for good (#7931). A pointer
/// click or closing the dialog's window is still safe.
pub(crate) async fn admit_keys(pid: u32, xid: u64) -> Result<(), Refusal> {
    if !crate::atspi::native::has_held_apps() {
        return Ok(());
    }
    let pid = if pid != 0 {
        Some(pid)
    } else {
        owner(move || wayland::window_pid(xid)).await
    };
    admit_keys_of(pid).await
}

/// [`admit_keys`] for `scope:"desktop"` keys, which go to
/// whichever app has keyboard focus. Checks whether any hold is active and
/// resolves focus before waiting, so healthy focused apps pay zero wait and
/// held focused apps wait at most once.
pub(crate) async fn admit_desktop_keys() -> Result<(), Refusal> {
    if !crate::atspi::native::has_held_apps() {
        return Ok(());
    }
    let focused = owner(wayland::focused_pid).await.filter(|&pid| pid != 0);
    if focused.is_some_and(|pid| !crate::atspi::native::is_app_held(pid)) {
        return Ok(());
    }
    admit_keys_of(focused).await
}

/// With no known app, a key may land in any that is still running an action.
async fn admit_keys_of(pid: Option<u32>) -> Result<(), Refusal> {
    use crate::atspi::native::{action_still_running, apps_still_running_action};
    let running = match pid {
        Some(pid) if action_still_running(pid, ACTION_RETURN_WAIT).await => Some(pid),
        Some(_) => None,
        None => {
            let running = apps_still_running_action(ACTION_RETURN_WAIT).await;
            running.first().copied()
        }
    };
    let Some(running) = running else {
        return Ok(());
    };
    let detail = match pid {
        Some(_) => "the app still runs its last element action, and a key now could hang it",
        None => "an app still runs its last element action, and nobody can say who has the focus",
    };
    let refusal = Refusal::new(RefusalCode::AppUnresponsive, detail);
    Err(refusal
        .reason("app_running_element_action")
        .target(running, None))
}

#[cfg(test)]
#[test]
fn only_a_chord_that_is_more_than_shift_can_be_a_shortcut() {
    let shortcut = |keys: &[&str]| {
        let keys: Vec<_> = keys.iter().map(|key| key.to_string()).collect();
        is_shortcut(&keys)
    };
    assert!(shortcut(&["ctrl"]) && shortcut(&["Shift", "Alt"]));
    assert!(!shortcut(&[]) && !shortcut(&["shift"]) && !shortcut(&["Shift"]));
}

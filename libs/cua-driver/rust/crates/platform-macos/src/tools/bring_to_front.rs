// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS `bring_to_front`.
//!
//! This is the explicit persistent-foreground escape hatch for focus-proxy
//! applications.  A successful native request is only a request receipt: when
//! an exact `window_id` is supplied, the tool independently verifies the
//! process, semantic key window, and per-display front position before it
//! says `activated: true`.
//!
//! Activation leaves a minimized window in the Dock, so the tool clears
//! `AXMinimized` first and reads it back. Without a `window_id` it restores
//! one window when the app would otherwise show none, and it never reports a
//! process whose windows all stayed in the Dock as brought to the foreground.
//! An app that has no window, or whose windows Accessibility cannot read, is
//! still activated, and the answer says that it shows none.

use std::time::{Duration, Instant};

use core_graphics::display::CGDisplay;
#[cfg(test)]
use cua_driver_core::tool::Tool;
use cua_driver_core::{
    desktop_state::{desktop, DesktopSnapshot, Window},
    os_backend::{ActivateWindow, Answer, Refusal},
    tool::DesktopLease,
};
use objc2::rc::Retained;
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
use serde_json::{json, Value};

use super::process_exists;
use crate::ax::bindings::{
    raise_exact_window_of_pid, scan_dock_windows, DockScan, DockWindow, MinimizedWindow,
};
use crate::focus::front::{await_process, confirm_front, remains_front, Front, Outcome};
use crate::windows::{
    is_description_indicator_shaped, overlap_area, WindowBounds, WindowDescription, WindowInfo,
};

/// How long AppKit may lag the kernel before a live pid counts as not an
/// application. On the macOS E2E guest the lookup missed a live, frontmost
/// app for under 200 ms; the bound leaves room for a loaded machine.
const APP_LOOKUP_GRACE: Duration = Duration::from_secs(1);
const APP_LOOKUP_POLL: Duration = Duration::from_millis(20);

/// How long a window may take to reach the screen, out of the Dock or with a
/// switch to its Space.
const RESTORE_TIMEOUT: Duration = Duration::from_secs(1);
/// How long a hidden app may take to show a window before its minimized ones
/// are looked at.
const UNHIDE_GRACE: Duration = Duration::from_millis(300);
const RESTORE_POLL: Duration = Duration::from_millis(20);

/// Why no `NSRunningApplication` could be had for a pid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppMissing {
    /// The kernel has no such process.
    Exited,
    /// The process lives, but AppKit never reported it as an application.
    NotAnApplication,
}

impl AppMissing {
    fn refusal(self, pid: i32) -> Refusal {
        let (code, message) = match self {
            Self::Exited => (
                "bring_to_front_pid_not_found",
                format!("bring_to_front: no running application for pid {pid} (process not found or exited)."),
            ),
            Self::NotAnApplication => (
                "bring_to_front_pid_not_application",
                format!("bring_to_front: pid {pid} is running but is not a registered application."),
            ),
        };
        not_requested(code, message, json!({"pid": pid}))
    }
}

/// `fields` say what the call named; nothing was activated.
fn not_requested(code: &'static str, message: String, fields: Value) -> Refusal {
    Refusal::other(code, message, fields)
        .with("activated", false)
        .with("request_accepted", false)
}

/// The running application for `pid`.
///
/// `runningApplicationWithProcessIdentifier` answers from AppKit's cache of
/// running applications, which can briefly miss a live app (seen right after
/// another app took activation). A nil there is not proof the process exited,
/// so ask the kernel, and wait for AppKit only while the process is alive.
fn running_application(pid: i32) -> Result<Retained<NSRunningApplication>, AppMissing> {
    await_application(
        || unsafe { NSRunningApplication::runningApplicationWithProcessIdentifier(pid) },
        || process_exists(pid),
        APP_LOOKUP_GRACE,
        APP_LOOKUP_POLL,
    )
}

/// Ask `read` now, whenever an app activates or a window changes, and at least
/// each `tick`, until it answers or `timeout` is over.
fn on_desktop_change<T>(
    timeout: Duration,
    tick: Duration,
    read: impl FnMut() -> Option<T>,
) -> Option<T> {
    desktop().poll(Instant::now() + timeout, tick, read)
}

fn await_application<T>(
    mut lookup: impl FnMut() -> Option<T>,
    mut alive: impl FnMut() -> bool,
    grace: Duration,
    poll: Duration,
) -> Result<T, AppMissing> {
    on_desktop_change(grace, poll, || match lookup() {
        Some(app) => Some(Ok(app)),
        None => (!alive()).then_some(Err(AppMissing::Exited)),
    })
    .unwrap_or(Err(AppMissing::NotAnApplication))
}

/// What became of a window's `AXMinimized`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Minimized {
    /// The last reading; `None` when it was not or could not be read.
    now: Option<bool>,
    /// It read minimized before the request and not minimized after it.
    restored: bool,
}

/// Take a minimized window out of the Dock. Only a reading decides whether it
/// left, never the app's answer to the request. A window that does not read
/// minimized gets no request.
fn restore_minimized(
    mut read: impl FnMut() -> Option<bool>,
    request: impl FnOnce(),
    timeout: Duration,
    poll: Duration,
) -> Minimized {
    let mut now = read();
    if now != Some(true) {
        return Minimized {
            now,
            restored: false,
        };
    }
    request();
    let restored = on_desktop_change(timeout, poll, || {
        now = read();
        (now == Some(false)).then_some(())
    })
    .is_some();
    Minimized { now, restored }
}

impl Minimized {
    /// `self`, or what `again` reads when the window still was minimized.
    fn unless_stuck(self, again: impl FnOnce() -> Option<bool>) -> Self {
        if self.now != Some(true) {
            return self;
        }
        let now = again();
        Self {
            now,
            restored: now == Some(false),
        }
    }
}

fn restore_window(window: &mut DockWindow) -> Minimized {
    let window = std::cell::RefCell::new(window);
    restore_minimized(
        || window.borrow_mut().minimized(),
        || window.borrow_mut().unminimize(),
        RESTORE_TIMEOUT,
        RESTORE_POLL,
    )
}

/// The window to restore for an app that shows none: its main window, else
/// the first standard window, else the first one listed.
fn primary_minimized(windows: &[MinimizedWindow]) -> Option<u32> {
    windows
        .iter()
        .filter(|window| window.window_id.is_some())
        .min_by_key(|window| (!window.main, !window.standard))
        .and_then(|window| window.window_id)
}

/// A window that was not on screen before its app was activated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OffScreenWindow {
    window_id: u32,
    /// It sits on a Space that no display shows.
    on_other_space: bool,
}

fn observe_off_screen_windows(pid: i32) -> Vec<OffScreenWindow> {
    let seen = crate::windows::pid_layer0_windows_with_space_snapshot(pid);
    off_screen_windows(
        seen.all_descriptions.as_deref().unwrap_or_default(),
        &seen.windows,
        pid,
    )
}

fn off_screen_windows(
    described: &[WindowDescription],
    spaces: &[WindowInfo],
    pid: i32,
) -> Vec<OffScreenWindow> {
    described
        .iter()
        .filter(|window| !window.is_on_screen && is_ordinary_window(window, pid))
        .map(|window| OffScreenWindow {
            window_id: window.window_id,
            on_other_space: spaces.iter().any(|info| {
                info.window_id == window.window_id
                    && info.on_current_space == Some(false)
                    // A closed window belongs to no Space at all.
                    && info.space_ids.as_ref().is_some_and(|ids| !ids.is_empty())
            }),
        })
        .collect()
}

/// Add the windows on other Spaces to a scan: `AXWindows` can leave them out,
/// so each one it does not list is asked for its own `AXMinimized`. One that
/// does not read minimized counts as open.
fn include_other_spaces(
    mut scan: DockScan,
    off_screen: &[OffScreenWindow],
    mut minimized: impl FnMut(u32) -> Option<bool>,
    budget: Duration,
) -> DockScan {
    let started = Instant::now();
    for window in off_screen.iter().filter(|window| window.on_other_space) {
        let window_id = Some(window.window_id);
        if scan.open.contains(&window.window_id)
            || scan
                .minimized
                .iter()
                .any(|seen| seen.window_id == window_id)
        {
            continue;
        }
        // An app that did not answer the scan does not answer this either.
        let readable = scan.complete && started.elapsed() < budget;
        if !readable {
            scan.complete = false;
        }
        if readable && minimized(window.window_id) == Some(true) {
            scan.minimized.push(MinimizedWindow {
                window_id,
                main: false,
                standard: true,
            });
        } else {
            scan.open.push(window.window_id);
        }
    }
    scan
}

/// What an activated process shows on screen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ProcessWindows {
    visible: usize,
    /// How many read minimized; `None` when that was not or could not be
    /// read. It is read only when no window is visible at first.
    minimized: Option<usize>,
    /// The window restored from the Dock.
    restored: Option<u32>,
    /// A window was asked to leave the Dock and was not seen to.
    stuck: bool,
    /// The app has a window that is not minimized, on another Space or
    /// hidden, and was given time to show it.
    awaited: bool,
}

/// Make sure an activated process shows a window. One that shows none gets
/// its primary minimized window restored, unless it has another window on
/// its way to the screen.
fn reveal_process_window(
    mut visible: impl FnMut() -> usize,
    mut scan: impl FnMut() -> DockScan,
    off_screen: &[OffScreenWindow],
    restore: impl FnOnce(u32) -> Minimized,
    grace: Duration,
    timeout: Duration,
    poll: Duration,
) -> ProcessWindows {
    let mut shown =
        |wait| on_desktop_change(wait, poll, || Some(visible()).filter(|n| *n > 0)).unwrap_or(0);
    // What was read counts even when other windows did not answer.
    let count = |scan: &DockScan| {
        (scan.complete || !scan.minimized.is_empty()).then_some(scan.minimized.len())
    };
    let at_once = shown(grace);
    if at_once > 0 {
        return ProcessWindows {
            visible: at_once,
            ..Default::default()
        };
    }
    let found = scan();
    if off_screen
        .iter()
        .any(|window| found.open.contains(&window.window_id))
    {
        return ProcessWindows {
            visible: shown(timeout),
            minimized: count(&found),
            awaited: true,
            ..Default::default()
        };
    }
    let Some(window_id) = primary_minimized(&found.minimized) else {
        return ProcessWindows {
            // One can have opened during the scan.
            visible: shown(Duration::ZERO),
            minimized: count(&found),
            ..Default::default()
        };
    };
    let restored = restore(window_id).restored;
    // A slow app can show the window without having answered in time.
    let visible = shown(if restored { timeout } else { Duration::ZERO });
    ProcessWindows {
        visible,
        minimized: count(&scan()),
        restored: restored.then_some(window_id),
        stuck: !restored,
        awaited: false,
    }
}

/// Whether a user could see this window of `pid` once it is on screen.
fn is_ordinary_window(window: &WindowDescription, pid: i32) -> bool {
    window.pid == pid
        && window.layer == 0
        && window.alpha > 0.0
        && window.bounds.width > 1.0
        && window.bounds.height > 1.0
        && !is_description_indicator_shaped(window)
}

/// The ordinary windows `pid` has on screen that a user can see.
fn visible_window_count(windows: &[WindowDescription], pid: i32) -> usize {
    windows
        .iter()
        .filter(|window| window.is_on_screen && is_ordinary_window(window, pid))
        .count()
}

fn observe_visible_windows(pid: i32) -> usize {
    let mut windows = crate::windows::on_screen_descriptions();
    windows.retain(|window| !crate::cursor::overlay::is_overlay_window(window.window_id));
    visible_window_count(&windows, pid)
}

/// The frontmost window that lies over part of the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Occluder {
    pid: i32,
    window_id: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ExactWindowObservation {
    workspace_frontmost_pid: Option<i32>,
    front_process_matches_target: Option<bool>,
    focused_window_id: Option<u32>,
    frontmost_ordinary_window_id: Option<u32>,
    process_front_window_on_display: Option<u32>,
    target_visible_ordinary: bool,
    occluder: Option<Occluder>,
    minimized: Minimized,
    timed_out: bool,
}

impl ExactWindowObservation {
    fn frontmost_pid(self, pid: i32) -> Option<i32> {
        match self.front_process_matches_target {
            Some(true) => Some(pid),
            Some(false) => None,
            None => self.workspace_frontmost_pid,
        }
    }

    fn process_activated(self, pid: i32) -> bool {
        self.frontmost_pid(pid) == Some(pid)
    }

    fn exact_window_focused(self, window_id: u32) -> bool {
        self.focused_window_id == Some(window_id)
    }

    fn exact_window_front_in_process_on_display(self, window_id: u32) -> bool {
        self.target_visible_ordinary && self.process_front_window_on_display == Some(window_id)
    }

    fn exact_window_frontmost_ordinary(self, window_id: u32) -> bool {
        self.target_visible_ordinary && self.frontmost_ordinary_window_id == Some(window_id)
    }

    fn exact_window_unobstructed(self) -> bool {
        self.target_visible_ordinary && self.occluder.is_none()
    }

    fn front(self, pid: i32, window_id: u32) -> Front {
        Front {
            process_activated: self.process_activated(pid),
            focused: self.exact_window_focused(window_id),
            // WindowServer still lists a window that is sliding into the Dock.
            front_in_process: self.exact_window_front_in_process_on_display(window_id)
                && self.minimized.now != Some(true),
            unanimous: self.workspace_frontmost_pid == Some(pid)
                && self.front_process_matches_target == Some(true)
                && self.exact_window_frontmost_ordinary(window_id),
        }
    }
}

fn active_display_bounds() -> Vec<WindowBounds> {
    let Ok(displays) = CGDisplay::active_displays() else {
        return Vec::new();
    };
    displays
        .into_iter()
        .map(|display| {
            let bounds = CGDisplay::new(display).bounds();
            WindowBounds {
                x: bounds.origin.x,
                y: bounds.origin.y,
                width: bounds.size.width,
                height: bounds.size.height,
            }
        })
        .collect()
}

fn display_holding(bounds: &WindowBounds, displays: &[WindowBounds]) -> Option<usize> {
    displays
        .iter()
        .enumerate()
        .map(|(index, display)| (index, overlap_area(bounds, display)))
        .filter(|(_, area)| *area > 0.0)
        .max_by(|(_, left), (_, right)| left.total_cmp(right))
        .map(|(index, _)| index)
}

/// `windows` is in WindowServer front-to-back order.
fn front_window_of_process_on_target_display(
    windows: &[WindowDescription],
    displays: &[WindowBounds],
    pid: i32,
    window_id: u32,
) -> Option<u32> {
    let target = windows.iter().find(|w| w.window_id == window_id)?;
    let target_display = display_holding(&target.bounds, displays);
    windows
        .iter()
        .find(|window| {
            window.pid == pid && display_holding(&window.bounds, displays) == target_display
        })
        .map(|window| window.window_id)
}

/// The frontmost layer-0 window above `window_id` that overlaps it, from a
/// front-to-back on-screen layer-0 window list. Bounds alone cannot tell
/// whether it takes pointer events, so it is reported as a possible
/// obstruction.
fn occluding_window(windows: &[WindowDescription], window_id: u32) -> Option<Occluder> {
    let target_index = windows.iter().position(|w| w.window_id == window_id)?;
    let target = &windows[target_index];
    windows[..target_index]
        .iter()
        .find(|w| overlap_area(&w.bounds, &target.bounds) > 0.0)
        .map(|w| Occluder {
            pid: w.pid,
            window_id: w.window_id,
        })
}

fn exclude_sharing_indicators(
    windows: &mut Vec<WindowDescription>,
    pid: i32,
    window_id: u32,
    identify: impl FnOnce() -> std::collections::HashSet<u32>,
) {
    if windows.iter().any(|window| {
        window.pid == pid
            && window.window_id != window_id
            && is_description_indicator_shaped(window)
    }) {
        let indicators = identify();
        windows.retain(|window| window.pid != pid || !indicators.contains(&window.window_id));
    }
}

fn observe_exact_window(pid: i32, window_id: u32) -> ExactWindowObservation {
    let mut windows = crate::windows::on_screen_descriptions();
    windows.retain(|window| {
        window.layer == 0 && !crate::cursor::overlay::is_overlay_window(window.window_id)
    });
    let occluder = occluding_window(&windows, window_id);
    exclude_sharing_indicators(
        &mut windows,
        pid,
        window_id,
        crate::windows::window_sharing_indicator_ids,
    );
    let target_visible_ordinary = windows
        .iter()
        .any(|window| window.pid == pid && window.window_id == window_id && window.layer == 0);
    let frontmost_ordinary_window_id = windows.first().map(|window| window.window_id);
    let displays = if windows.iter().filter(|w| w.pid == pid).nth(1).is_some() {
        active_display_bounds()
    } else {
        Vec::new()
    };
    let process_front_window_on_display =
        front_window_of_process_on_target_display(&windows, &displays, pid, window_id);
    ExactWindowObservation {
        workspace_frontmost_pid: crate::apps::frontmost_pid_fresh(),
        front_process_matches_target: crate::input::skylight::front_process_matches(pid, window_id),
        focused_window_id: crate::ax::bindings::focused_window_id_of_pid(pid)
            .map(|window| window.own),
        frontmost_ordinary_window_id,
        process_front_window_on_display,
        target_visible_ordinary,
        occluder,
        minimized: Minimized::default(),
        timed_out: false,
    }
}

/// Whether the window is front already, with nothing to activate. Every read
/// in an observation is WindowServer or AX state, so AppKit can still hold
/// another app active (as during a relaunch), and AX focus can hold while the
/// NSWindow is not key, which leaves native menu commands disabled: the early
/// return asks for both again.
fn already_front(observation: ExactWindowObservation, pid: i32, window_id: u32) -> bool {
    observation.front(pid, window_id).exact()
        && observation.exact_window_frontmost_ordinary(window_id)
        && observation
            .workspace_frontmost_pid
            .is_none_or(|front| front == pid)
}

/// Read `AXMinimized` for a window that otherwise is front already: every
/// other source still names a window that is sliding into the Dock.
fn with_minimized(
    seen: ExactWindowObservation,
    pid: i32,
    window_id: u32,
    minimized: impl FnOnce() -> Option<bool>,
) -> ExactWindowObservation {
    if !already_front(seen, pid, window_id) {
        return seen;
    }
    ExactWindowObservation {
        minimized: Minimized {
            now: minimized(),
            restored: false,
        },
        ..seen
    }
}

fn wait_for_exact_window(
    pid: i32,
    window_id: u32,
    before: DesktopSnapshot,
) -> ExactWindowObservation {
    let target = Window {
        pid: pid as u32,
        id: window_id.into(),
    };
    let (observation, timed_out) = confirm_front(
        target,
        before,
        || observe_exact_window(pid, window_id),
        |seen| seen.front(pid, window_id),
    );
    ExactWindowObservation {
        timed_out,
        ..observation
    }
}

/// Activate `pid` and make `window_id` its key window exactly as
/// `bring_to_front` does (SkyLight process front, exact make-key, Cocoa
/// activation, AX raise), then wait for the exact postcondition. It borrows
/// the front for one action, so it leaves a minimized window in the Dock.
/// Blocking.
///
/// Used by the foreground `type_text` rung: a SkyLight front alone does not
/// make the app active for AppKit, so a window the typing opens (Chrome's
/// omnibox suggestions) hands the front back to the previous app mid-string.
pub(crate) fn activate_exact_window_blocking(pid: i32, window_id: u32) -> bool {
    let Ok(app) = running_application(pid) else {
        return false;
    };
    let before = desktop().snapshot();
    crate::input::skylight::set_front_process_persistently(pid, window_id);
    crate::input::skylight::make_exact_window_key(pid, window_id);
    crate::input::skylight::invalidate_primed_key_windows();
    unsafe {
        app.activateWithOptions(NSApplicationActivationOptions::NSApplicationActivateAllWindows)
    };
    crate::input::skylight::invalidate_primed_key_windows();
    crate::apps::invalidate_frontmost_pid_cache();
    raise_exact_window_of_pid(pid, window_id);
    let observation = wait_for_exact_window(pid, window_id, before);
    !observation.timed_out && observation.front(pid, window_id).exact()
}

/// Ask `pid` to take activation back through Cocoa after a foreground action
/// that activated another app with [`activate_exact_window_blocking`]. Only
/// the app's own key window comes forward. Best effort: macOS may refuse an
/// activation requested by a background process.
pub(crate) fn reactivate_application(pid: i32) -> bool {
    let Ok(app) = running_application(pid) else {
        return false;
    };
    crate::input::skylight::invalidate_primed_key_windows();
    let activated = unsafe { app.activateWithOptions(NSApplicationActivationOptions::empty()) };
    crate::input::skylight::invalidate_primed_key_windows();
    crate::apps::invalidate_frontmost_pid_cache();
    activated
}

fn exact_result(
    pid: i32,
    window_id: u32,
    path: &'static str,
    request_accepted: bool,
    observation: ExactWindowObservation,
) -> Result<Answer, Refusal> {
    let timed_out = observation.timed_out;
    let front = observation.front(pid, window_id);
    let outcome = front.outcome(request_accepted, timed_out);
    let activated = outcome == Outcome::Activated;
    let Front {
        process_activated,
        focused: exact_window_focused,
        front_in_process: exact_window_front_on_display,
        ..
    } = front;
    let frontmost_pid = observation.frontmost_pid(pid);
    let exact_window_frontmost_ordinary = observation.exact_window_frontmost_ordinary(window_id);
    let unobstructed = observation.exact_window_unobstructed();
    let still_minimized = observation.minimized.now == Some(true);
    let mut failing_predicates = front.failing(timed_out);
    if still_minimized {
        failing_predicates.push("not_minimized");
    }
    let mut structured = json!({
        "status": outcome.as_str(),
        "code": if activated {
            "bring_to_front_exact_window_verified"
        } else if still_minimized {
            "bring_to_front_window_still_minimized"
        } else {
            "bring_to_front_exact_window_unverified"
        },
        "pid": pid,
        "window_id": window_id,
        "activated": activated,
        "path": path,
        "request_accepted": request_accepted,
        "process_activated": process_activated,
        "minimized": observation.minimized.now,
        "unminimized": observation.minimized.restored,
        "timed_out": timed_out,
        "exact_window_effect": {
            "verified": activated,
            "process_activated": process_activated,
            "focused": exact_window_focused,
            "front_in_process_on_display": exact_window_front_on_display,
            "frontmost_ordinary": exact_window_frontmost_ordinary,
            "target_visible_ordinary": observation.target_visible_ordinary,
            "unobstructed": unobstructed,
            "timed_out": timed_out,
        },
        "observed": {
            "frontmost_pid": frontmost_pid,
            "workspace_frontmost_pid": observation.workspace_frontmost_pid,
            "front_process_matches_target": observation.front_process_matches_target,
            "focused_window_id": observation.focused_window_id,
            "frontmost_ordinary_window_id": observation.frontmost_ordinary_window_id,
            "process_front_window_on_display": observation.process_front_window_on_display,
            "occluding_window": observation.occluder.map(|occluder| json!({
                "pid": occluder.pid,
                "window_id": occluder.window_id,
            })),
        }
    });
    if !failing_predicates.is_empty() {
        structured["failing_predicates"] = json!(failing_predicates);
    }
    if activated {
        let mut text = format!("Brought exact window {window_id} for pid {pid} to the foreground.");
        if observation.minimized.restored {
            text.push_str(" It was minimized and has been restored from the Dock.");
        }
        if let Some(occluder) = observation.occluder {
            text.push_str(&format!(
                " Window {} of pid {} lies over part of it and may intercept desktop \
                 pointer input at a covered point.",
                occluder.window_id, occluder.pid
            ));
        }
        Ok(Answer::new(text, structured))
    } else if still_minimized {
        Err(Refusal::reported(
            format!(
            "bring_to_front: window {window_id} of pid {pid} is still minimized in the Dock: the \
             app did not restore it (process_activated={process_activated})."
        ),
            structured,
        ))
    } else {
        Err(Refusal::reported(
            format!(
                "bring_to_front: exact window {window_id} for pid {pid} was not verified \
             as the frontmost process's focused window and the front window of that process \
             on its display (request_accepted={request_accepted}, \
             process_activated={process_activated}, focused={exact_window_focused}, \
             front_in_process_on_display={exact_window_front_on_display}, \
             timed_out={timed_out}, failing={}).",
                failing_predicates.join(",")
            ),
            structured,
        ))
    }
}

/// The answer to a call without a `window_id`. `windows` is `None` when the
/// process never became frontmost, so its windows were not looked at.
fn process_result(
    pid: i32,
    request_accepted: bool,
    process_activated: bool,
    windows: Option<ProcessWindows>,
) -> Result<Answer, Refusal> {
    let seen = windows.unwrap_or_default();
    let (code, message) = match windows {
        Some(_) if !process_activated => (
            "bring_to_front_process_unverified",
            Err(format!("pid {pid} did not stay frontmost")),
        ),
        None => (
            "bring_to_front_process_unverified",
            Err(format!("pid {pid} did not become frontmost")),
        ),
        Some(ProcessWindows {
            visible: 1..,
            restored,
            ..
        }) => (
            "bring_to_front_process_verified",
            Ok(match restored {
                Some(window_id) => format!(
                    "Brought pid {pid} to the foreground and restored its minimized window \
                     {window_id} from the Dock."
                ),
                None => format!("Brought pid {pid} to the foreground."),
            }),
        ),
        Some(ProcessWindows {
            restored: Some(window_id),
            ..
        }) => (
            "bring_to_front_window_not_visible",
            Err(format!(
                "pid {pid} is frontmost and window {window_id} is no longer minimized, but no \
                 window of it is on screen"
            )),
        ),
        Some(ProcessWindows {
            minimized: Some(count @ 1..),
            awaited: true,
            ..
        }) => (
            "bring_to_front_window_not_visible",
            Err(format!(
                "pid {pid} is frontmost but shows no window: an open one did not reach the \
                 screen, and {count} stay minimized in the Dock"
            )),
        ),
        Some(ProcessWindows {
            minimized: Some(count @ 1..),
            ..
        }) => (
            "bring_to_front_window_still_minimized",
            Err(format!(
                "pid {pid} is frontmost but shows no window: {count} still minimized in the Dock"
            )),
        ),
        Some(ProcessWindows { stuck: true, .. }) => (
            "bring_to_front_window_not_visible",
            Err(format!(
                "pid {pid} is frontmost but shows no window: whether its minimized window left \
                 the Dock could not be confirmed"
            )),
        ),
        // No window is known to be minimized, so activating it was the whole job.
        Some(ProcessWindows { awaited: true, .. }) => (
            "bring_to_front_process_verified",
            Ok(format!(
                "Activated pid {pid}, but its open window is not on screen; it may be on another \
                 Space."
            )),
        ),
        Some(ProcessWindows {
            minimized: Some(_), ..
        }) => (
            "bring_to_front_process_verified",
            Ok(format!(
                "Activated pid {pid}, but it has no visible or minimized window to bring forward."
            )),
        ),
        Some(ProcessWindows {
            minimized: None, ..
        }) => (
            "bring_to_front_process_verified",
            Ok(format!(
                "Activated pid {pid}, but it shows no window, and whether it has minimized ones \
                 could not be read."
            )),
        ),
    };
    let activated = message.is_ok();
    let structured = json!({
        "status": if activated {
            "activated"
        } else if request_accepted || process_activated {
            "partial"
        } else {
            "failed"
        },
        "code": code,
        "pid": pid,
        "window_id": Value::Null,
        "activated": activated,
        "path": "cocoa",
        "request_accepted": request_accepted,
        "process_activated": process_activated,
        "visible_windows": windows.map(|windows| windows.visible),
        "minimized_windows": seen.minimized,
        "unminimized": seen.restored.is_some(),
        "unminimized_window_id": seen.restored,
    });
    match message {
        Ok(text) => Ok(Answer::new(text, structured)),
        Err(text) => Err(Refusal::reported(
            format!("bring_to_front: {text} (request_accepted={request_accepted})."),
            structured,
        )),
    }
}

impl super::backend::Native {
    pub(super) async fn bring_to_front(&self, target: ActivateWindow) -> Result<Answer, Refusal> {
        cua_driver_core::desktop_state::desktop().note_activation();
        let pid = target.pid as i32;
        let window_id = target.window_id.map(|id| id as u32);

        // Activation, the own-process main-queue raise and the verification
        // poll all block; keep them off the async worker. The worker keeps the
        // desktop lease, so a cancelled call cannot hand the lane on early.
        let lease = DesktopLease::current();
        cua_driver_core::desktop_state::spawn_blocking(move || {
            let _lease = lease;
            Self::activate_blocking(pid, window_id)
        })
        .await
        .unwrap_or_else(|error| {
            Err(Refusal::failed(format!(
                "bring_to_front: activation worker failed: {error}"
            )))
        })
    }
}

impl super::backend::Native {
    fn activate_blocking(pid: i32, window_id: Option<u32>) -> Result<Answer, Refusal> {
        let app = running_application(pid).map_err(|missing| missing.refusal(pid))?;

        if let Some(window_id) = window_id {
            let Some(window) = crate::windows::describe_window(window_id) else {
                return Err(not_requested(
                    "bring_to_front_window_not_found",
                    format!(
                    "bring_to_front: window_id {window_id} is stale or unknown; call list_windows \
                     for a current one."
                ),
                    json!({"pid": pid, "window_id": window_id}),
                ));
            };
            if window.pid != pid {
                return Err(not_requested(
                    "bring_to_front_window_pid_mismatch",
                    format!(
                    "bring_to_front: window_id {window_id} is owned by pid {}, not pid {pid}; call \
                     list_windows for a current pair.",
                    window.pid
                ),
                    json!({"pid": pid, "window_id": window_id, "owner_pid": window.pid}),
                ));
            }
            if window.layer != 0 {
                return Err(not_requested("bring_to_front_window_not_ordinary", format!(
                    "bring_to_front: window_id {window_id} is layer {}, not an ordinary layer-0 window.",
                    window.layer
                ), json!({"pid": pid, "window_id": window_id, "layer": window.layer})));
            }

            let mut dock_window = DockWindow::new(pid, window_id);
            if let Some((request_accepted, confirmed)) = remains_front(
                || {
                    with_minimized(observe_exact_window(pid, window_id), pid, window_id, || {
                        dock_window.minimized()
                    })
                },
                |seen| already_front(*seen, pid, window_id),
                || {
                    let native_key_requested =
                        crate::input::skylight::make_exact_window_key(pid, window_id);
                    crate::input::skylight::invalidate_primed_key_windows();
                    let cocoa_accepted =
                        unsafe { app.activateWithOptions(NSApplicationActivationOptions::empty()) };
                    crate::input::skylight::invalidate_primed_key_windows();
                    crate::apps::invalidate_frontmost_pid_cache();
                    native_key_requested || cocoa_accepted
                },
            ) {
                return exact_result(pid, window_id, "already_front", request_accepted, confirmed);
            }

            // Activation, AXRaise and AXMain all leave a minimized window in
            // the Dock, so it has to come out first. A hidden app can ignore
            // that request.
            unsafe {
                if app.isHidden() {
                    app.unhide();
                }
            }
            let minimized = restore_window(&mut dock_window);

            // The persistent kCPSNoWindows request owns process activation
            // without broadly ordering every application window. The separate
            // kCPSUserGenerated sequence then makes only the requested window
            // native-key. Pair both with public Cocoa activation and re-assert
            // only the exact AX window below; the three independent
            // postconditions remain authoritative over every request receipt.
            let before = desktop().snapshot();
            let skylight_process_accepted =
                crate::input::skylight::set_front_process_persistently(pid, window_id);
            let skylight_exact_accepted =
                crate::input::skylight::make_exact_window_key(pid, window_id);
            crate::input::skylight::invalidate_primed_key_windows();
            let cocoa_accepted = unsafe {
                app.activateWithOptions(
                    NSApplicationActivationOptions::NSApplicationActivateAllWindows,
                )
            };
            crate::input::skylight::invalidate_primed_key_windows();
            crate::apps::invalidate_frontmost_pid_cache();
            // An app that ignored the request while it was hidden or inactive
            // gets it once more when it is active.
            let minimized = minimized.unless_stuck(|| {
                await_process(|| crate::apps::frontmost_pid_fresh() == Some(pid));
                restore_window(&mut dock_window).now
            });
            let ax_window_requested = raise_exact_window_of_pid(pid, window_id);
            let path = match (
                skylight_process_accepted,
                skylight_exact_accepted,
                cocoa_accepted,
                ax_window_requested,
            ) {
                (true, true, true, true) => "skylight_process_exact_cocoa_ax",
                (true, true, _, _) => "skylight_process_exact",
                (true, false, _, true) => "skylight_process_ax",
                (true, false, _, false) => "skylight_process",
                (false, true, true, true) => "skylight_exact_cocoa_ax",
                (false, true, _, _) => "skylight_exact",
                (false, false, true, true) => "cocoa_ax",
                (false, false, true, false) => "cocoa",
                (false, false, false, true) => "ax",
                (false, false, false, false) => "none",
            };
            let request_accepted = skylight_process_accepted
                || skylight_exact_accepted
                || cocoa_accepted
                || ax_window_requested;
            let observation = wait_for_exact_window(pid, window_id, before);
            // A slow app may have restored it in the meantime.
            let minimized = minimized.unless_stuck(|| dock_window.minimized());
            return exact_result(
                pid,
                window_id,
                path,
                request_accepted,
                ExactWindowObservation {
                    minimized,
                    ..observation
                },
            );
        }

        // What activation has to bring on screen is only told apart before it.
        let hidden = unsafe { app.isHidden() };
        let off_screen = if observe_visible_windows(pid) == 0 {
            observe_off_screen_windows(pid)
        } else {
            Vec::new()
        };
        crate::input::skylight::invalidate_primed_key_windows();
        let request_accepted = unsafe {
            app.activateWithOptions(NSApplicationActivationOptions::NSApplicationActivateAllWindows)
        };
        crate::input::skylight::invalidate_primed_key_windows();
        crate::apps::invalidate_frontmost_pid_cache();
        let frontmost = || crate::apps::frontmost_pid_fresh() == Some(pid);
        if !await_process(frontmost) {
            return process_result(pid, request_accepted, false, None);
        }
        let windows = reveal_process_window(
            || observe_visible_windows(pid),
            || {
                include_other_spaces(
                    scan_dock_windows(pid),
                    &off_screen,
                    |window_id| DockWindow::new(pid, window_id).minimized(),
                    RESTORE_TIMEOUT,
                )
            },
            &off_screen,
            |window_id| {
                let minimized = restore_window(&mut DockWindow::new(pid, window_id));
                if minimized.restored {
                    raise_exact_window_of_pid(pid, window_id);
                }
                minimized
            },
            if hidden { UNHIDE_GRACE } else { Duration::ZERO },
            RESTORE_TIMEOUT,
            RESTORE_POLL,
        );
        // Waiting for a window takes time in which another app can take the
        // front.
        let waited = windows.restored.is_some() || windows.stuck || windows.awaited;
        let process_activated = !waited || await_process(frontmost);
        process_result(pid, request_accepted, process_activated, Some(windows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::focus::front::FRONT_TIMEOUT;
    use cua_driver_core::protocol::ToolResult;

    const NO_WAIT: Duration = Duration::ZERO;

    fn exact_result(
        pid: i32,
        window_id: u32,
        path: &'static str,
        request_accepted: bool,
        observation: ExactWindowObservation,
    ) -> ToolResult {
        super::exact_result(pid, window_id, path, request_accepted, observation).into()
    }

    fn process_result(
        pid: i32,
        request_accepted: bool,
        process_activated: bool,
        windows: Option<ProcessWindows>,
    ) -> ToolResult {
        super::process_result(pid, request_accepted, process_activated, windows).into()
    }

    #[test]
    fn a_live_app_that_appkit_reports_late_is_found() {
        let mut lookups = 0;
        let found = await_application(
            || {
                lookups += 1;
                (lookups == 3).then_some("app")
            },
            || true,
            Duration::from_secs(5),
            NO_WAIT,
        );
        assert_eq!(found, Ok("app"));
        assert_eq!(lookups, 3);
    }

    #[test]
    fn an_exited_process_fails_without_waiting() {
        let started = Instant::now();
        let found = await_application(
            || None::<()>,
            || false,
            Duration::from_secs(5),
            Duration::from_secs(1),
        );
        assert_eq!(found, Err(AppMissing::Exited));
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn a_live_process_appkit_never_reports_is_not_an_application() {
        let found = await_application(
            || None::<()>,
            || true,
            Duration::from_millis(30),
            Duration::from_millis(5),
        );
        assert_eq!(found, Err(AppMissing::NotAnApplication));
    }

    #[test]
    fn the_kernel_oracle_tells_a_live_pid_from_a_reaped_one() {
        assert!(process_exists(std::process::id() as i32));
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id() as i32;
        child.wait().unwrap();
        assert!(!process_exists(pid));
        assert!(!process_exists(0));
        assert!(!process_exists(-1));
    }

    #[test]
    fn a_reaped_pid_is_reported_as_exited() {
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id() as i32;
        child.wait().unwrap();
        let result = super::super::backend::Native::activate_blocking(pid, None).unwrap_err();
        let structured = result.fields();
        assert_eq!(structured["code"], "bring_to_front_pid_not_found");
        assert_eq!(structured["activated"], false);
    }

    fn observation(
        workspace_frontmost_pid: Option<i32>,
        front_process_matches_target: Option<bool>,
        focused_window_id: Option<u32>,
        frontmost_ordinary_window_id: Option<u32>,
        target_visible_ordinary: bool,
    ) -> ExactWindowObservation {
        ExactWindowObservation {
            workspace_frontmost_pid,
            front_process_matches_target,
            focused_window_id,
            frontmost_ordinary_window_id,
            process_front_window_on_display: frontmost_ordinary_window_id,
            target_visible_ordinary,
            occluder: None,
            minimized: Minimized::default(),
            timed_out: false,
        }
    }

    fn contested_observation(
        focused_window_id: Option<u32>,
        global_front_window_id: Option<u32>,
        process_front_window_on_display: Option<u32>,
    ) -> ExactWindowObservation {
        ExactWindowObservation {
            workspace_frontmost_pid: Some(42),
            front_process_matches_target: Some(true),
            focused_window_id,
            frontmost_ordinary_window_id: global_front_window_id,
            process_front_window_on_display,
            target_visible_ordinary: true,
            occluder: None,
            minimized: Minimized::default(),
            timed_out: false,
        }
    }

    fn outcome(
        request_accepted: bool,
        pid: i32,
        window_id: u32,
        seen: ExactWindowObservation,
    ) -> Outcome {
        seen.front(pid, window_id)
            .outcome(request_accepted, seen.timed_out)
    }

    fn side_by_side_displays() -> Vec<WindowBounds> {
        vec![
            WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
            },
            WindowBounds {
                x: 1920.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
            },
        ]
    }

    fn window(window_id: u32, pid: i32, x: f64) -> WindowDescription {
        window_sized(window_id, pid, 0, x, 800.0, 600.0)
    }

    fn window_sized(
        window_id: u32,
        pid: i32,
        layer: i32,
        x: f64,
        width: f64,
        height: f64,
    ) -> WindowDescription {
        WindowDescription {
            window_id,
            pid,
            app_name: "Target".into(),
            title: format!("window {window_id}"),
            bounds: WindowBounds {
                x,
                y: 100.0,
                width,
                height,
            },
            layer,
            is_on_screen: true,
            alpha: 1.0,
        }
    }

    const OWN_PROCESS_CHILD: &str = "CUA_TEST_BRING_TO_FRONT_OWN_PROCESS_CHILD";

    /// Runs in a child process: registering this process with AppKit would
    /// send every other test's input-source call to a main queue the test
    /// harness never drains.
    #[test]
    fn own_process_activation_does_not_block_the_async_worker() {
        if !crate::session::has_graphic_access() {
            eprintln!("skipped: no window server session");
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tools::bring_to_front::tests::own_process_activation_child",
                "--ignored",
                "--nocapture",
            ])
            .env(OWN_PROCESS_CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "child failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }

    #[test]
    #[ignore = "child of own_process_activation_does_not_block_the_async_worker"]
    fn own_process_activation_child() {
        use objc2::{class, msg_send, runtime::AnyObject};
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Arc;

        assert!(
            std::env::var_os(OWN_PROCESS_CHILD).is_some(),
            "run through own_process_activation_does_not_block_the_async_worker"
        );
        // A Prohibited app never activates, so the process check polls for
        // the whole FRONT_TIMEOUT.
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            let _: bool = msg_send![app, setActivationPolicy: 2i64];
        }
        let pid = std::process::id() as i32;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let ticks = Arc::new(AtomicU32::new(0));
        let (result, elapsed, ticks_during) = runtime.block_on(async {
            let counter = Arc::clone(&ticks);
            let ticker = tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    counter.fetch_add(1, Ordering::Relaxed);
                }
            });
            let started = Instant::now();
            let result = std::sync::Arc::new(crate::tools::ToolState::new(false, false, None))
                .tool(cua_driver_core::os_backend::Operation::Activate)
                .invoke(json!({ "pid": pid }))
                .await;
            let elapsed = started.elapsed();
            let ticks_during = ticks.load(Ordering::Relaxed);
            ticker.abort();
            (result, elapsed, ticks_during)
        });
        let structured = result.structured_content.expect("structured result");
        assert_eq!(structured["code"], "bring_to_front_process_unverified");
        assert!(elapsed >= FRONT_TIMEOUT, "poll ended early: {elapsed:?}");
        // One worker thread: a blocked invoke lets the ticker run zero times.
        assert!(
            ticks_during >= 20,
            "async worker stalled: {ticks_during} ticks in {elapsed:?}"
        );
        // A call cancelled mid-activation keeps the desktop lane until its
        // worker stops.
        let lane_wait = runtime.block_on(async {
            let call = cua_driver_core::tool::DesktopCall::acquire().await.unwrap();
            let activate = std::sync::Arc::new(crate::tools::ToolState::new(false, false, None))
                .tool(cua_driver_core::os_backend::Operation::Activate);
            let invoke = call.scope(activate.invoke(json!({ "pid": pid })));
            assert!(tokio::time::timeout(Duration::from_millis(100), invoke)
                .await
                .is_err());
            drop(call);
            let started = Instant::now();
            let next = cua_driver_core::tool::DesktopCall::acquire().await;
            assert!(next.is_ok(), "the lane refused instead of waiting");
            started.elapsed()
        });
        assert!(
            lane_wait >= FRONT_TIMEOUT / 2,
            "lane handed on while the worker still ran: {lane_wait:?}"
        );
    }

    #[test]
    fn only_agreeing_workspace_skylight_and_window_order_are_unanimous() {
        let exact = observation(Some(42), Some(true), Some(7), Some(7), true);
        assert!(exact.front(42, 7).unanimous);
        for partial in [
            ExactWindowObservation {
                workspace_frontmost_pid: Some(43),
                ..exact
            },
            ExactWindowObservation {
                front_process_matches_target: None,
                ..exact
            },
            ExactWindowObservation {
                frontmost_ordinary_window_id: Some(8),
                ..exact
            },
        ] {
            let front = partial.front(42, 7);
            assert!(front.exact() && !front.unanimous);
        }
    }

    #[test]
    fn only_a_focused_frontmost_window_of_the_active_process_skips_activation() {
        assert!(already_front(
            contested_observation(Some(7), Some(7), Some(7)),
            42,
            7
        ));
        assert!(!already_front(
            contested_observation(Some(7), Some(900), Some(7)),
            42,
            7
        ));
        assert!(!already_front(
            contested_observation(Some(8), Some(7), Some(7)),
            42,
            7
        ));
        assert!(!already_front(
            observation(Some(42), Some(false), Some(7), Some(7), true),
            42,
            7
        ));
    }

    #[test]
    fn a_front_process_pid_other_than_the_window_owner_still_activates() {
        assert!(!already_front(
            observation(Some(515), Some(true), Some(7), Some(7), true),
            42,
            7
        ));
        assert!(already_front(
            observation(None, Some(true), Some(7), Some(7), true),
            42,
            7
        ));
    }

    #[test]
    fn another_applications_window_on_top_does_not_unverify_the_reveal() {
        let contested = contested_observation(Some(7), Some(900), Some(7));
        assert_eq!(outcome(true, 42, 7, contested), Outcome::Activated);
        let structured = exact_result(42, 7, "skylight_process_exact_cocoa_ax", true, contested)
            .structured_content
            .expect("structured result");
        assert_eq!(structured["activated"], true);
        assert_eq!(
            structured["exact_window_effect"]["front_in_process_on_display"],
            true
        );
        assert_eq!(
            structured["exact_window_effect"]["frontmost_ordinary"],
            false
        );
        assert_eq!(structured["observed"]["process_front_window_on_display"], 7);
        assert_eq!(structured["observed"]["frontmost_ordinary_window_id"], 900);
    }

    #[test]
    fn a_verified_target_under_another_applications_window_reports_the_occluder() {
        // #5385: the target process is front and its dialog is key and front
        // in that process, while another application's window covers it.
        let covered = ExactWindowObservation {
            occluder: Some(Occluder {
                pid: 200,
                window_id: 400,
            }),
            ..contested_observation(Some(7), Some(400), Some(7))
        };
        let result = exact_result(42, 7, "skylight_process_exact_cocoa_ax", true, covered);
        assert_eq!(result.is_error, None);
        let text = format!("{:?}", result.content);
        assert!(
            text.contains("Window 400 of pid 200 lies over part of it"),
            "{text}"
        );
        let structured = result.structured_content.expect("structured result");
        assert_eq!(structured["activated"], true);
        assert_eq!(structured["exact_window_effect"]["unobstructed"], false);
        assert_eq!(structured["observed"]["occluding_window"]["pid"], 200);
        assert_eq!(structured["observed"]["occluding_window"]["window_id"], 400);

        let clear = exact_result(
            42,
            7,
            "skylight_process_exact_cocoa_ax",
            true,
            contested_observation(Some(7), Some(7), Some(7)),
        )
        .structured_content
        .expect("structured result");
        assert_eq!(clear["exact_window_effect"]["unobstructed"], true);
        assert_eq!(clear["observed"]["occluding_window"], Value::Null);
    }

    #[test]
    fn only_an_overlapping_window_above_the_target_occludes_it() {
        let target = window(7, 42, 100.0);
        let covering = window(400, 200, 300.0);
        assert_eq!(
            occluding_window(&[covering.clone(), target.clone()], 7),
            Some(Occluder {
                pid: 200,
                window_id: 400
            })
        );
        // Below the target.
        assert_eq!(
            occluding_window(&[target.clone(), covering.clone()], 7),
            None
        );
        // Front, but on the other display.
        assert_eq!(
            occluding_window(&[window(400, 200, 2000.0), target.clone()], 7),
            None
        );
        // The frontmost of several wins (slice is front to back).
        assert_eq!(
            occluding_window(&[window(500, 300, 500.0), covering.clone(), target], 7),
            Some(Occluder {
                pid: 300,
                window_id: 500
            })
        );
        // A target that is not on screen has no occluder to report.
        assert_eq!(occluding_window(&[covering], 7), None);
    }

    #[test]
    fn a_sibling_window_of_the_same_application_in_front_is_only_partial() {
        assert_eq!(
            outcome(
                true,
                42,
                7,
                contested_observation(Some(7), Some(8), Some(8))
            ),
            Outcome::Partial
        );
    }

    #[test]
    fn an_appkit_sharing_indicator_is_not_a_sibling_but_can_still_obscure_the_target() {
        // Front to back: indicator 8 (66x20) in front of target 7, foreign indicator 9 behind.
        let mut windows = vec![
            window_sized(8, 42, 0, 100.0, 66.0, 20.0),
            window(7, 42, 100.0),
            window_sized(9, 99, 0, 200.0, 66.0, 20.0),
        ];
        assert_eq!(occluding_window(&windows, 7).unwrap().window_id, 8);
        let mut calls = 0usize;
        exclude_sharing_indicators(&mut windows, 42, 7, || {
            calls += 1;
            [8, 9].into()
        });
        assert_eq!(calls, 1);
        assert_eq!(
            front_window_of_process_on_target_display(&windows, &[], 42, 7),
            Some(7)
        );
        assert!(windows.iter().any(|window| window.window_id == 9));
        // A full-size sibling in front of the target does not trigger the indicator lookup.
        windows.insert(0, window(10, 42, 100.0));
        exclude_sharing_indicators(&mut windows, 42, 7, || {
            panic!("non-indicator sibling must skip sharing-indicator lookup")
        });
        assert_eq!(
            front_window_of_process_on_target_display(&windows, &[], 42, 7),
            Some(10)
        );
    }

    #[test]
    fn exclude_sharing_indicators_gates_lookup_on_indicator_shaped_siblings() {
        let target = window(7, 42, 100.0);
        let skipped_cases = [
            // No sibling at all, even if the target itself is indicator-sized.
            vec![window_sized(7, 42, 0, 100.0, 66.0, 20.0)],
            // Indicator-sized window owned by another pid.
            vec![window_sized(9, 99, 0, 100.0, 66.0, 20.0), target.clone()],
            // Indicator-sized sibling on a non-zero layer.
            vec![window_sized(8, 42, 3, 100.0, 66.0, 20.0), target.clone()],
            // Just outside the 32..=200 x 12..=40 indicator bounds.
            vec![window_sized(8, 42, 0, 100.0, 31.0, 12.0), target.clone()],
            vec![window_sized(8, 42, 0, 100.0, 201.0, 40.0), target.clone()],
            vec![window_sized(8, 42, 0, 100.0, 32.0, 11.0), target.clone()],
            vec![window_sized(8, 42, 0, 100.0, 200.0, 41.0), target.clone()],
        ];
        for mut windows in skipped_cases {
            let before = windows.clone();
            exclude_sharing_indicators(&mut windows, 42, 7, || {
                panic!("lookup must not run without an indicator-shaped sibling of pid 42")
            });
            assert_eq!(windows, before);
        }

        for (width, height) in [(32.0, 12.0), (66.0, 20.0), (200.0, 40.0)] {
            let mut windows = vec![window_sized(8, 42, 0, 100.0, width, height), target.clone()];
            let mut called = false;
            exclude_sharing_indicators(&mut windows, 42, 7, || {
                called = true;
                [8].into()
            });
            assert!(called, "expected lookup for {width}x{height} sibling");
            assert_eq!(windows, vec![target.clone()]);
        }
    }

    #[test]
    fn a_sibling_in_front_on_another_display_leaves_the_target_front_where_it_sits() {
        let windows = vec![window(8, 42, 2000.0), window(7, 42, 100.0)];
        let displays = side_by_side_displays();
        assert_eq!(
            front_window_of_process_on_target_display(&windows, &displays, 42, 7),
            Some(7)
        );
        assert_eq!(
            front_window_of_process_on_target_display(&windows, &displays, 42, 8),
            Some(8)
        );
    }

    #[test]
    fn a_sibling_in_front_on_the_same_display_takes_the_front_position() {
        let windows = vec![
            window(9, 99, 200.0),
            window(8, 42, 500.0),
            window(7, 42, 100.0),
        ];
        assert_eq!(
            front_window_of_process_on_target_display(&windows, &side_by_side_displays(), 42, 7),
            Some(8)
        );
    }

    #[test]
    fn without_display_bounds_every_window_of_the_process_competes() {
        let windows = vec![window(8, 42, 2000.0), window(7, 42, 100.0)];
        assert_eq!(
            front_window_of_process_on_target_display(&windows, &[], 42, 7),
            Some(8)
        );
    }

    #[test]
    fn exact_success_requires_process_focus_and_front_position_on_its_display() {
        assert_eq!(
            outcome(
                true,
                42,
                7,
                observation(Some(9), Some(true), Some(7), Some(7), true),
            ),
            Outcome::Activated
        );
        for incomplete in [
            observation(Some(42), Some(false), Some(7), Some(7), true),
            observation(Some(42), Some(true), Some(8), Some(7), true),
            observation(Some(42), Some(true), Some(7), Some(8), true),
            observation(Some(42), Some(true), Some(7), Some(7), false),
        ] {
            assert_eq!(outcome(true, 42, 7, incomplete), Outcome::Partial);
        }
    }

    #[test]
    fn process_oracle_falls_back_to_workspace_only_when_skylight_is_unavailable() {
        assert_eq!(
            outcome(
                true,
                42,
                7,
                observation(Some(42), None, Some(7), Some(7), true),
            ),
            Outcome::Activated
        );
        assert_eq!(
            outcome(
                true,
                42,
                7,
                observation(Some(9), None, Some(7), Some(7), true),
            ),
            Outcome::Partial
        );
    }

    #[test]
    fn request_acceptance_or_z_order_alone_is_only_partial() {
        assert_eq!(
            outcome(
                true,
                42,
                7,
                observation(Some(42), Some(true), Some(8), Some(7), true),
            ),
            Outcome::Partial
        );
        assert_eq!(
            outcome(
                false,
                42,
                7,
                observation(None, Some(false), None, Some(7), true),
            ),
            Outcome::Partial
        );
    }

    #[test]
    fn no_request_and_no_observed_effect_is_failed() {
        assert_eq!(
            outcome(
                false,
                42,
                7,
                observation(Some(9), Some(false), Some(8), Some(8), true),
            ),
            Outcome::Failed
        );
    }

    #[test]
    fn partial_result_keeps_request_process_and_exact_effect_distinct() {
        let result = exact_result(
            42,
            7,
            "skylight_ax",
            true,
            observation(Some(9), Some(true), Some(8), Some(7), true),
        );
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured result");
        assert_eq!(structured["status"], "partial");
        assert_eq!(structured["activated"], false);
        assert_eq!(structured["request_accepted"], true);
        assert_eq!(structured["process_activated"], true);
        assert_eq!(structured["observed"]["frontmost_pid"], 42);
        assert_eq!(structured["observed"]["workspace_frontmost_pid"], 9);
        assert_eq!(structured["observed"]["front_process_matches_target"], true);
        assert_eq!(structured["exact_window_effect"]["focused"], false);
        assert_eq!(
            structured["exact_window_effect"]["frontmost_ordinary"],
            true
        );
        assert_eq!(structured["exact_window_effect"]["verified"], false);
    }

    #[test]
    fn structured_frontmost_pid_never_echoes_stale_workspace_state_as_authoritative() {
        let definite_negative = exact_result(
            42,
            7,
            "skylight_ax",
            true,
            observation(Some(42), Some(false), Some(7), Some(7), true),
        )
        .structured_content
        .expect("structured negative result");
        assert_eq!(definite_negative["process_activated"], false);
        assert_eq!(definite_negative["observed"]["frontmost_pid"], Value::Null);
        assert_eq!(definite_negative["observed"]["workspace_frontmost_pid"], 42);

        let fallback = exact_result(
            42,
            7,
            "cocoa_ax",
            true,
            observation(Some(42), None, Some(7), Some(7), true),
        )
        .structured_content
        .expect("structured fallback result");
        assert_eq!(fallback["process_activated"], true);
        assert_eq!(fallback["observed"]["frontmost_pid"], 42);
        assert_eq!(fallback["observed"]["workspace_frontmost_pid"], 42);
    }

    #[test]
    fn verified_result_is_the_only_non_error_exact_mapping() {
        let result = exact_result(
            42,
            7,
            "skylight_ax",
            true,
            observation(Some(9), Some(true), Some(7), Some(7), true),
        );
        assert_eq!(result.is_error, None);
        let structured = result.structured_content.expect("structured result");
        assert_eq!(structured["status"], "activated");
        assert_eq!(structured["activated"], true);
        assert_eq!(structured["timed_out"], false);
        assert_eq!(structured["exact_window_effect"]["verified"], true);
        assert_eq!(structured["exact_window_effect"]["process_activated"], true);
        assert_eq!(structured["exact_window_effect"]["timed_out"], false);
        assert!(structured.get("failing_predicates").is_none());
    }

    #[test]
    fn unverified_result_with_all_five_window_booleans_true_exposes_exact_failing_predicate() {
        let exact = observation(Some(42), Some(true), Some(7), Some(7), true);

        // Case 1: every live predicate matched, but verification timed out before stability confirmation.
        let timed_out = exact_result(
            42,
            7,
            "skylight_process_exact_cocoa_ax",
            true,
            ExactWindowObservation {
                timed_out: true,
                ..exact
            },
        );
        assert_eq!(timed_out.is_error, Some(true));
        let structured = timed_out.structured_content.expect("structured result");
        assert_eq!(structured["code"], "bring_to_front_exact_window_unverified");
        assert_eq!(structured["activated"], false);
        assert_eq!(structured["timed_out"], true);
        assert_eq!(structured["exact_window_effect"]["verified"], false);
        assert_eq!(structured["exact_window_effect"]["process_activated"], true);
        assert_eq!(structured["exact_window_effect"]["focused"], true);
        assert_eq!(
            structured["exact_window_effect"]["front_in_process_on_display"],
            true
        );
        assert_eq!(
            structured["exact_window_effect"]["frontmost_ordinary"],
            true
        );
        assert_eq!(
            structured["exact_window_effect"]["target_visible_ordinary"],
            true
        );
        assert_eq!(structured["exact_window_effect"]["unobstructed"], true);
        assert_eq!(structured["exact_window_effect"]["timed_out"], true);
        assert_eq!(
            structured["failing_predicates"],
            json!(["stability_confirmed"])
        );
        let text = format!("{:?}", timed_out.content);
        assert!(text.contains("timed_out=true"), "{text}");
        assert!(text.contains("failing=stability_confirmed"), "{text}");

        // Case 2: the window looks front/focused/unobstructed, but another process is frontmost.
        let wrong_process = exact_result(
            42,
            7,
            "skylight_process_exact_cocoa_ax",
            true,
            ExactWindowObservation {
                front_process_matches_target: Some(false),
                ..exact
            },
        );
        assert_eq!(wrong_process.is_error, Some(true));
        let structured = wrong_process.structured_content.expect("structured result");
        assert_eq!(structured["exact_window_effect"]["verified"], false);
        assert_eq!(
            structured["exact_window_effect"]["process_activated"],
            false
        );
        assert_eq!(structured["exact_window_effect"]["timed_out"], false);
        assert_eq!(
            structured["failing_predicates"],
            json!(["process_activated"])
        );
    }

    fn minimized_window(window_id: u32, main: bool, standard: bool) -> MinimizedWindow {
        MinimizedWindow {
            window_id: Some(window_id),
            main,
            standard,
        }
    }

    fn scanned(minimized: Vec<MinimizedWindow>, open: Vec<u32>) -> DockScan {
        DockScan {
            minimized,
            open,
            complete: true,
        }
    }

    /// Run `restore_minimized` over scripted readings; the last one repeats.
    fn restore_over(readings: &[Option<bool>]) -> (Minimized, usize) {
        let (mut reads, mut requests) = (0, 0);
        let result = restore_minimized(
            || {
                let reading = readings[reads.min(readings.len() - 1)];
                reads += 1;
                reading
            },
            || requests += 1,
            Duration::from_millis(20),
            Duration::from_millis(1),
        );
        (result, requests)
    }

    #[test]
    fn only_a_window_that_reads_minimized_is_asked_to_leave_the_dock() {
        for reading in [Some(false), None] {
            let (minimized, requests) = restore_over(&[reading]);
            assert_eq!(requests, 0);
            assert_eq!(
                minimized,
                Minimized {
                    now: reading,
                    restored: false
                }
            );
        }
        let (minimized, requests) = restore_over(&[Some(true), Some(true), Some(false)]);
        assert_eq!(requests, 1);
        assert_eq!(
            minimized,
            Minimized {
                now: Some(false),
                restored: true
            }
        );
    }

    #[test]
    fn a_window_that_keeps_reading_minimized_is_not_restored() {
        for (readings, now) in [
            (vec![Some(true)], Some(true)),
            // It stopped answering: unknown, not restored.
            (vec![Some(true), None], None),
        ] {
            let (minimized, requests) = restore_over(&readings);
            assert_eq!(requests, 1);
            assert_eq!(
                minimized,
                Minimized {
                    now,
                    restored: false
                }
            );
        }
    }

    #[test]
    fn the_main_then_the_first_standard_minimized_window_is_primary() {
        let panel = minimized_window(1, false, false);
        let first = minimized_window(2, false, true);
        let second = minimized_window(3, false, true);
        let main = minimized_window(4, true, true);
        assert_eq!(primary_minimized(&[panel, first, second, main]), Some(4));
        assert_eq!(primary_minimized(&[panel, first, second]), Some(2));
        assert_eq!(primary_minimized(&[panel]), Some(1));
        assert_eq!(primary_minimized(&[]), None);
        let unaddressable = MinimizedWindow {
            window_id: None,
            ..main
        };
        assert_eq!(primary_minimized(&[unaddressable, panel]), Some(1));
        assert_eq!(primary_minimized(&[unaddressable]), None);
    }

    #[test]
    fn an_app_that_shows_a_window_keeps_its_minimized_ones_in_the_dock() {
        let mut reads = 0;
        let windows = reveal_process_window(
            || {
                reads += 1;
                // Unhiding takes a moment.
                usize::from(reads > 2) * 2
            },
            || panic!("a visible window needs no minimized lookup"),
            &[],
            |_| panic!("a visible window needs no restore"),
            Duration::from_secs(5),
            NO_WAIT,
            NO_WAIT,
        );
        assert_eq!(
            windows,
            ProcessWindows {
                visible: 2,
                ..Default::default()
            }
        );
        let result = process_result(42, true, true, Some(windows));
        assert_eq!(result.is_error, None);
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["code"], "bring_to_front_process_verified");
        assert_eq!(structured["visible_windows"], 2);
        assert_eq!(structured["unminimized"], false);
    }

    /// An app with minimized windows 7 (main) and 8 whose restore ends in
    /// `after`, with `visible_after` windows on screen from then on.
    fn reveal_all_minimized(after: Minimized, visible_after: usize) -> ProcessWindows {
        let asked = std::cell::Cell::new(false);
        reveal_process_window(
            || if asked.get() { visible_after } else { 0 },
            || {
                let mut windows = vec![minimized_window(8, false, true)];
                if !(asked.get() && (after.restored || visible_after > 0)) {
                    windows.push(minimized_window(7, true, true));
                }
                scanned(windows, Vec::new())
            },
            &[],
            |window_id| {
                assert_eq!(window_id, 7);
                asked.set(true);
                after
            },
            NO_WAIT,
            NO_WAIT,
            NO_WAIT,
        )
    }

    #[test]
    fn an_app_with_only_minimized_windows_gets_its_primary_one_restored() {
        let restored = Minimized {
            now: Some(false),
            restored: true,
        };
        let windows = reveal_all_minimized(restored, 1);
        assert_eq!(
            windows,
            ProcessWindows {
                visible: 1,
                minimized: Some(1),
                restored: Some(7),
                ..Default::default()
            }
        );
        let result = process_result(42, true, true, Some(windows));
        assert_eq!(result.is_error, None);
        assert!(format!("{:?}", result.content).contains("restored its minimized window 7"));
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["activated"], true);
        assert_eq!(structured["unminimized"], true);
        assert_eq!(structured["unminimized_window_id"], 7);
        assert_eq!(structured["visible_windows"], 1);
        assert_eq!(structured["minimized_windows"], 1);

        // AXMinimized cleared, yet nothing reached the screen.
        let hidden = process_result(42, true, true, Some(reveal_all_minimized(restored, 0)));
        assert_eq!(hidden.is_error, Some(true));
        let structured = hidden.structured_content.unwrap();
        assert_eq!(structured["code"], "bring_to_front_window_not_visible");
        assert_eq!(structured["activated"], false);
        assert_eq!(structured["unminimized"], true);

        // Another app took the front during the restore.
        let lost = process_result(42, true, false, Some(windows));
        assert_eq!(lost.is_error, Some(true));
        assert_eq!(lost.structured_content.unwrap()["activated"], false);
    }

    #[test]
    fn an_active_process_whose_windows_stay_minimized_is_not_a_success() {
        let stuck = Minimized {
            now: Some(true),
            restored: false,
        };
        let result = process_result(42, true, true, Some(reveal_all_minimized(stuck, 0)));
        assert_eq!(result.is_error, Some(true));
        let text = format!("{:?}", result.content);
        assert!(text.contains("2 still minimized in the Dock"), "{text}");
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["code"], "bring_to_front_window_still_minimized");
        assert_eq!(structured["status"], "partial");
        assert_eq!(structured["activated"], false);
        assert_eq!(structured["process_activated"], true);
        assert_eq!(structured["visible_windows"], 0);
        assert_eq!(structured["minimized_windows"], 2);
        assert_eq!(structured["unminimized"], false);
        assert_eq!(structured["unminimized_window_id"], Value::Null);
    }

    #[test]
    fn a_window_that_reached_the_screen_counts_although_its_restore_was_inconclusive() {
        for now in [Some(true), None] {
            let slow = Minimized {
                now,
                restored: false,
            };
            let windows = reveal_all_minimized(slow, 1);
            assert_eq!(windows.visible, 1);
            assert!(windows.stuck);
            let result = process_result(42, true, true, Some(windows));
            assert_eq!(result.is_error, None);
            let structured = result.structured_content.unwrap();
            assert_eq!(structured["code"], "bring_to_front_process_verified");
            assert_eq!(structured["visible_windows"], 1);
            assert_eq!(structured["minimized_windows"], 1);
            assert_eq!(structured["unminimized"], false);
        }
    }

    #[test]
    fn a_minimized_window_that_was_found_and_not_restored_is_never_a_success() {
        let stuck = Minimized {
            now: None,
            restored: false,
        };
        // The app stopped answering, or the window closed, after the first scan.
        for (rescan, minimized) in [
            (DockScan::default(), Value::Null),
            (scanned(Vec::new(), Vec::new()), json!(0)),
        ] {
            let mut scans = 0;
            let windows = reveal_process_window(
                || 0,
                || {
                    scans += 1;
                    match scans {
                        1 => scanned(vec![minimized_window(7, true, true)], Vec::new()),
                        _ => rescan.clone(),
                    }
                },
                &[],
                |_| stuck,
                NO_WAIT,
                NO_WAIT,
                NO_WAIT,
            );
            let result = process_result(42, true, true, Some(windows));
            assert_eq!(result.is_error, Some(true));
            let structured = result.structured_content.unwrap();
            assert_eq!(structured["code"], "bring_to_front_window_not_visible");
            assert_eq!(structured["minimized_windows"], minimized);
        }

        // One that gives no id cannot be asked, and one that was found counts
        // although another did not answer.
        let unaddressable = DockScan {
            minimized: vec![MinimizedWindow {
                window_id: None,
                ..minimized_window(7, true, true)
            }],
            ..DockScan::default()
        };
        let windows = reveal_process_window(
            || 0,
            || unaddressable.clone(),
            &[],
            |_| panic!("a window without an id cannot be asked"),
            NO_WAIT,
            NO_WAIT,
            NO_WAIT,
        );
        let result = process_result(42, true, true, Some(windows));
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            result.structured_content.unwrap()["code"],
            "bring_to_front_window_still_minimized"
        );
    }

    #[test]
    fn an_app_without_visible_windows_is_activated_at_once_and_says_so() {
        // No AX windows, and Accessibility off for the process.
        for (scan, minimized, says) in [
            (
                scanned(Vec::new(), Vec::new()),
                json!(0),
                "no visible or minimized window",
            ),
            (
                DockScan::default(),
                Value::Null,
                "whether it has minimized ones could not be read",
            ),
        ] {
            let started = Instant::now();
            let windows = reveal_process_window(
                || 0,
                || scan.clone(),
                &[],
                |_| panic!("nothing to restore"),
                NO_WAIT,
                Duration::from_secs(30),
                Duration::from_secs(30),
            );
            assert!(started.elapsed() < Duration::from_secs(10), "it waited");
            let result = process_result(42, true, true, Some(windows));
            assert_eq!(result.is_error, None);
            let text = format!("{:?}", result.content);
            assert!(text.contains(says), "{text}");
            assert!(!text.contains("to the foreground"), "{text}");
            let structured = result.structured_content.unwrap();
            assert_eq!(structured["code"], "bring_to_front_process_verified");
            assert_eq!(structured["activated"], true);
            assert_eq!(structured["visible_windows"], 0);
            assert_eq!(structured["minimized_windows"], minimized);
        }
    }

    /// An app with window 7 in the Dock and window 9 open on another Space,
    /// which is on screen from read `shown_at` on.
    fn reveal_from_another_space(docked: bool, shown_at: usize) -> ProcessWindows {
        let mut reads = 0;
        let docked = docked.then(|| minimized_window(7, true, true));
        let elsewhere = OffScreenWindow {
            window_id: 9,
            on_other_space: true,
        };
        reveal_process_window(
            || {
                reads += 1;
                usize::from(reads >= shown_at)
            },
            || scanned(docked.into_iter().collect(), vec![9]),
            &[elsewhere],
            |_| panic!("the open window is on its way: leave the Dock alone"),
            NO_WAIT,
            Duration::from_millis(30),
            Duration::from_millis(1),
        )
    }

    #[test]
    fn a_window_on_another_space_is_awaited_instead_of_restoring_one_from_the_dock() {
        let windows = reveal_from_another_space(true, 4);
        assert_eq!(
            windows,
            ProcessWindows {
                visible: 1,
                minimized: Some(1),
                awaited: true,
                ..Default::default()
            }
        );
        let result = process_result(42, true, true, Some(windows));
        assert_eq!(result.is_error, None);

        // It never came: a success only while nothing is known to be minimized.
        let alone = reveal_from_another_space(false, usize::MAX);
        let result = process_result(42, true, true, Some(alone));
        assert_eq!(result.is_error, None);
        assert!(format!("{:?}", result.content).contains("not on screen"));
        assert_eq!(result.structured_content.unwrap()["visible_windows"], 0);

        let docked = reveal_from_another_space(true, usize::MAX);
        let result = process_result(42, true, true, Some(docked));
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["code"], "bring_to_front_window_not_visible");
        assert_eq!(structured["minimized_windows"], 1);
    }

    #[test]
    fn only_an_ordinary_window_in_a_space_no_display_shows_is_on_another_space() {
        let off = |window: WindowDescription| WindowDescription {
            is_on_screen: false,
            ..window
        };
        let described = [
            window(1, 42, 0.0),
            off(window(2, 42, 0.0)),
            off(window(3, 42, 0.0)),
            off(window(4, 42, 0.0)),
            off(window(5, 99, 0.0)),
            off(window_sized(6, 42, 3, 0.0, 800.0, 600.0)),
        ];
        let space = |window_id, on_current_space, space_ids| WindowInfo {
            window_id,
            pid: 42,
            app_name: "Target".into(),
            title: String::new(),
            bounds: described[0].bounds.clone(),
            layer: 0,
            z_index: None,
            is_on_screen: false,
            current_space_id: Some(1),
            on_current_space,
            space_ids: Some(space_ids),
            kind: Default::default(),
        };
        let spaces = [
            space(2, Some(false), vec![8]),
            // A closed window its app kept belongs to no Space.
            space(3, Some(false), Vec::new()),
            space(4, Some(true), vec![1]),
        ];
        let off_screen = off_screen_windows(&described, &spaces, 42);
        let expected = [(2, true), (3, false), (4, false)];
        assert_eq!(
            off_screen,
            expected.map(|(window_id, on_other_space)| OffScreenWindow {
                window_id,
                on_other_space
            })
        );
    }

    #[test]
    fn an_unlisted_window_on_another_space_is_asked_whether_it_is_minimized() {
        let on_other_space = |window_id| OffScreenWindow {
            window_id,
            on_other_space: true,
        };
        let off_screen = [
            on_other_space(1),
            on_other_space(2),
            on_other_space(3),
            on_other_space(4),
            OffScreenWindow {
                window_id: 5,
                on_other_space: false,
            },
        ];
        let listed = scanned(vec![minimized_window(1, true, true)], vec![2]);
        let mut asked = Vec::new();
        let scan = include_other_spaces(
            listed.clone(),
            &off_screen,
            |window_id| {
                asked.push(window_id);
                (window_id == 3).then_some(true)
            },
            Duration::from_secs(30),
        );
        assert_eq!(asked, [3, 4]);
        let docked = vec![
            minimized_window(1, true, true),
            minimized_window(3, false, true),
        ];
        assert_eq!(scan, scanned(docked, vec![2, 4]));

        // Neither an app that does not answer nor a spent budget is asked.
        for (scan, budget) in [
            (DockScan::default(), Duration::from_secs(30)),
            (listed, Duration::ZERO),
        ] {
            let scan = include_other_spaces(scan, &off_screen, |_| panic!("asked"), budget);
            assert!(!scan.complete);
            assert!(scan.open.contains(&3) && scan.open.contains(&4));
        }
    }

    #[test]
    fn an_unverified_process_reports_no_window_facts() {
        for (accepted, status) in [(true, "partial"), (false, "failed")] {
            let result = process_result(42, accepted, false, None);
            assert_eq!(result.is_error, Some(true));
            let structured = result.structured_content.unwrap();
            assert_eq!(structured["code"], "bring_to_front_process_unverified");
            assert_eq!(structured["status"], status);
            assert_eq!(structured["process_activated"], false);
            assert_eq!(structured["visible_windows"], Value::Null);
        }
    }

    #[test]
    fn visible_windows_are_the_ordinary_ones_a_user_can_see() {
        let transparent = WindowDescription {
            alpha: 0.0,
            ..window(4, 42, 0.0)
        };
        let off_screen = WindowDescription {
            is_on_screen: false,
            ..window(5, 42, 0.0)
        };
        let windows = [
            window(1, 42, 0.0),
            window(2, 99, 0.0),
            window_sized(3, 42, 3, 0.0, 800.0, 600.0),
            transparent,
            off_screen,
            window_sized(6, 42, 0, 0.0, 1.0, 1.0),
            window_sized(7, 42, 0, 0.0, 66.0, 20.0),
        ];
        assert_eq!(visible_window_count(&windows, 42), 1);
        assert_eq!(visible_window_count(&windows, 7), 0);
    }

    #[test]
    fn a_window_sliding_into_the_dock_is_not_already_front() {
        let front = contested_observation(Some(7), Some(7), Some(7));
        let read = |now| with_minimized(front, 42, 7, || now);
        assert!(!already_front(read(Some(true)), 42, 7));
        for now in [Some(false), None] {
            assert!(already_front(read(now), 42, 7));
        }
        // The early return reports what was read.
        let structured = exact_result(42, 7, "already_front", true, read(Some(false)))
            .structured_content
            .unwrap();
        assert_eq!(structured["activated"], true);
        assert_eq!(structured["minimized"], false);

        // Minimized between the two observations: the full path takes over.
        let mut readings = [Some(false), Some(true)].into_iter();
        let answer = remains_front(
            || with_minimized(front, 42, 7, || readings.next().unwrap()),
            |seen| already_front(*seen, 42, 7),
            || true,
        );
        assert_eq!(answer, None);

        // A window that is not front anyway costs no read.
        let behind = contested_observation(Some(8), Some(8), Some(8));
        with_minimized(behind, 42, 7, || panic!("read"));
    }

    #[test]
    fn an_app_that_ignores_a_restore_while_hidden_or_inactive_is_asked_once_more() {
        let active = std::cell::Cell::new(false);
        let minimized = std::cell::Cell::new(true);
        let requests = std::cell::Cell::new(0);
        let restore = || {
            restore_minimized(
                || Some(minimized.get()),
                || {
                    requests.set(requests.get() + 1);
                    minimized.set(!active.get());
                },
                NO_WAIT,
                NO_WAIT,
            )
        };
        let first = restore();
        assert_eq!(first.now, Some(true));
        let second = first.unless_stuck(|| {
            active.set(true);
            restore().now
        });
        let restored = Minimized {
            now: Some(false),
            restored: true,
        };
        assert_eq!(second, restored);
        assert_eq!(requests.get(), 2);
        // Only a window that still reads minimized is asked again.
        for settled in [restored, Minimized::default()] {
            assert_eq!(settled.unless_stuck(|| panic!("asked again")), settled);
        }
        let stuck = first.unless_stuck(|| Some(true));
        assert_eq!((stuck.now, stuck.restored), (Some(true), false));
    }

    #[test]
    fn an_exact_window_that_reads_minimized_is_never_activated() {
        // Every other fact holds, as while the window slides into the Dock.
        let front = contested_observation(Some(7), Some(7), Some(7));
        let stuck = ExactWindowObservation {
            minimized: Minimized {
                now: Some(true),
                restored: false,
            },
            ..front
        };
        let result = exact_result(42, 7, "skylight_process_exact_cocoa_ax", true, stuck);
        assert_eq!(result.is_error, Some(true));
        assert!(format!("{:?}", result.content).contains("still minimized in the Dock"));
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["code"], "bring_to_front_window_still_minimized");
        assert_eq!(structured["activated"], false);
        assert_eq!(structured["exact_window_effect"]["verified"], false);
        assert_eq!(structured["minimized"], true);
        assert_eq!(structured["unminimized"], false);
        assert_eq!(
            structured["failing_predicates"],
            json!(["front_in_process_on_display", "not_minimized"])
        );

        let restored = ExactWindowObservation {
            minimized: Minimized {
                now: Some(false),
                restored: true,
            },
            ..front
        };
        let result = exact_result(42, 7, "skylight_process_exact_cocoa_ax", true, restored);
        assert_eq!(result.is_error, None);
        assert!(format!("{:?}", result.content).contains("restored from the Dock"));
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["activated"], true);
        assert_eq!(structured["minimized"], false);
        assert_eq!(structured["unminimized"], true);
    }

    /// Every result reaches the client with its facts and its error flag.
    #[test]
    fn every_result_conforms_to_the_tool_protocol() {
        use cua_driver_core::mcp_result::conforming_tool_result;
        let front = contested_observation(Some(7), Some(7), Some(7));
        let seen = |visible, minimized, restored| {
            Some(ProcessWindows {
                visible,
                minimized,
                restored,
                ..Default::default()
            })
        };
        let results = [
            process_result(42, true, true, seen(1, None, None)),
            process_result(42, true, true, seen(1, Some(0), Some(7))),
            process_result(42, true, true, seen(0, Some(0), None)),
            process_result(42, true, true, seen(0, Some(2), None)),
            process_result(42, true, true, seen(0, None, None)),
            process_result(
                42,
                true,
                true,
                Some(reveal_from_another_space(false, 9_999)),
            ),
            process_result(42, true, true, Some(reveal_from_another_space(true, 9_999))),
            process_result(42, false, false, None),
            exact_result(42, 7, "ax", true, front),
            exact_result(
                42,
                7,
                "ax",
                true,
                ExactWindowObservation {
                    minimized: Minimized {
                        now: Some(true),
                        restored: false,
                    },
                    ..front
                },
            ),
        ];
        for result in results {
            let raw = serde_json::to_value(&result).unwrap();
            let wire = conforming_tool_result("bring_to_front", raw.clone());
            assert_eq!(wire["content"], raw["content"]);
            assert_eq!(wire["isError"], raw["isError"]);
            for (key, value) in raw["structuredContent"].as_object().unwrap() {
                assert_eq!(&wire["structuredContent"][key], value, "{key} in {wire}");
            }
        }
    }
}

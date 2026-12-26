// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS `bring_to_front`.
//!
//! This is the explicit persistent-foreground escape hatch for focus-proxy
//! applications.  A successful native request is only a request receipt: when
//! an exact `window_id` is supplied, the tool independently verifies the
//! process, semantic key window, and per-display front position before it
//! says `activated: true`.

use std::time::Duration;

use core_graphics::display::CGDisplay;
use cua_driver_core::pacing::poll_until;
#[cfg(test)]
use cua_driver_core::tool::Tool;
use cua_driver_core::{
    desktop_state::{desktop, DesktopSnapshot, Window},
    protocol::ToolResult,
    tool::DesktopLease,
};
use objc2::rc::Retained;
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
use serde_json::{json, Value};

use super::process_exists;
use crate::ax::bindings::raise_exact_window_of_pid;
use crate::focus::front::{await_process, confirm_front, remains_front, Front, Outcome};
use crate::windows::{
    is_description_indicator_shaped, overlap_area, WindowBounds, WindowDescription,
};

/// How long AppKit may lag the kernel before a live pid counts as not an
/// application. On the macOS E2E guest the lookup missed a live, frontmost
/// app for under 200 ms; the bound leaves room for a loaded machine.
const APP_LOOKUP_GRACE: Duration = Duration::from_secs(1);
const APP_LOOKUP_POLL: Duration = Duration::from_millis(20);

/// Why no `NSRunningApplication` could be had for a pid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppMissing {
    /// The kernel has no such process.
    Exited,
    /// The process lives, but AppKit never reported it as an application.
    NotAnApplication,
}

impl AppMissing {
    fn result(self, pid: i32) -> ToolResult {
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
        ToolResult::error(message).with_structured(json!({
            "code": code,
            "pid": pid,
            "activated": false,
            "request_accepted": false,
        }))
    }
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

fn await_application<T>(
    mut lookup: impl FnMut() -> Option<T>,
    mut alive: impl FnMut() -> bool,
    grace: Duration,
    poll: Duration,
) -> Result<T, AppMissing> {
    poll_until(grace, poll, || match lookup() {
        Some(app) => Some(Ok(app)),
        None => (!alive()).then_some(Err(AppMissing::Exited)),
    })
    .unwrap_or(Err(AppMissing::NotAnApplication))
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
            front_in_process: self.exact_window_front_in_process_on_display(window_id),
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
/// activation, AX raise), then wait for the exact postcondition. Blocking.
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
) -> ToolResult {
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
    let failing_predicates = front.failing(timed_out);
    let mut structured = json!({
        "status": outcome.as_str(),
        "code": if activated { "bring_to_front_exact_window_verified" } else { "bring_to_front_exact_window_unverified" },
        "pid": pid,
        "window_id": window_id,
        "activated": activated,
        "path": path,
        "request_accepted": request_accepted,
        "process_activated": process_activated,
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
        if let Some(occluder) = observation.occluder {
            text.push_str(&format!(
                " Window {} of pid {} lies over part of it and may intercept desktop \
                 pointer input at a covered point.",
                occluder.window_id, occluder.pid
            ));
        }
        ToolResult::text(text).with_structured(structured)
    } else {
        ToolResult::error(format!(
            "bring_to_front: exact window {window_id} for pid {pid} was not verified \
             as the frontmost process's focused window and the front window of that process \
             on its display (request_accepted={request_accepted}, \
             process_activated={process_activated}, focused={exact_window_focused}, \
             front_in_process_on_display={exact_window_front_on_display}, \
             timed_out={timed_out}, failing={}).",
            failing_predicates.join(",")
        ))
        .with_structured(structured)
    }
}

use cua_driver_core::os_backend::ActivateWindow;
impl super::backend::Native {
    pub(super) async fn bring_to_front(&self, target: ActivateWindow) -> ToolResult {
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
            ToolResult::error(format!("bring_to_front: activation worker failed: {error}"))
        })
    }
}

impl super::backend::Native {
    fn activate_blocking(pid: i32, window_id: Option<u32>) -> ToolResult {
        let app = match running_application(pid) {
            Ok(app) => app,
            Err(missing) => return missing.result(pid),
        };

        if let Some(window_id) = window_id {
            let Some(window) = crate::windows::describe_window(window_id) else {
                return ToolResult::error(format!(
                    "bring_to_front: window_id {window_id} is stale or unknown; call list_windows \
                     for a current one."
                ))
                .with_structured(json!({
                    "code": "bring_to_front_window_not_found",
                    "pid": pid,
                    "window_id": window_id,
                    "activated": false,
                    "request_accepted": false,
                }));
            };
            if window.pid != pid {
                return ToolResult::error(format!(
                    "bring_to_front: window_id {window_id} is owned by pid {}, not pid {pid}; call \
                     list_windows for a current pair.",
                    window.pid
                ))
                .with_structured(json!({
                    "code": "bring_to_front_window_pid_mismatch",
                    "pid": pid,
                    "window_id": window_id,
                    "owner_pid": window.pid,
                    "activated": false,
                    "request_accepted": false,
                }));
            }
            if window.layer != 0 {
                return ToolResult::error(format!(
                    "bring_to_front: window_id {window_id} is layer {}, not an ordinary layer-0 window.",
                    window.layer
                ))
                .with_structured(json!({
                    "code": "bring_to_front_window_not_ordinary",
                    "pid": pid,
                    "window_id": window_id,
                    "layer": window.layer,
                    "activated": false,
                    "request_accepted": false,
                }));
            }

            if let Some((request_accepted, confirmed)) = remains_front(
                || observe_exact_window(pid, window_id),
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
            return exact_result(
                pid,
                window_id,
                path,
                request_accepted,
                wait_for_exact_window(pid, window_id, before),
            );
        }

        crate::input::skylight::invalidate_primed_key_windows();
        let request_accepted = unsafe {
            app.activateWithOptions(NSApplicationActivationOptions::NSApplicationActivateAllWindows)
        };
        crate::input::skylight::invalidate_primed_key_windows();
        crate::apps::invalidate_frontmost_pid_cache();
        let activated = await_process(|| crate::apps::frontmost_pid_fresh() == Some(pid));
        let structured = json!({
            "status": if activated { "activated" } else if request_accepted { "partial" } else { "failed" },
            "code": if activated { "bring_to_front_process_verified" } else { "bring_to_front_process_unverified" },
            "pid": pid,
            "window_id": Value::Null,
            "activated": activated,
            "path": "cocoa",
            "request_accepted": request_accepted,
            "process_activated": activated,
        });
        if activated {
            ToolResult::text(format!("Brought pid {pid} to the foreground."))
                .with_structured(structured)
        } else {
            ToolResult::error(format!(
                "bring_to_front: pid {pid} did not become frontmost (request_accepted={request_accepted})."
            ))
            .with_structured(structured)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::focus::front::FRONT_TIMEOUT;
    use std::time::Instant;

    const NO_WAIT: Duration = Duration::ZERO;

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
        let result = super::super::backend::Native::activate_blocking(pid, None);
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured refusal");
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
}

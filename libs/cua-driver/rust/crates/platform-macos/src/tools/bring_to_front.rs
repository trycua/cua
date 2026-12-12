// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS `bring_to_front`.
//!
//! This is the explicit persistent-foreground escape hatch for focus-proxy
//! applications.  A successful native request is only a request receipt: when
//! an exact `window_id` is supplied, the tool independently verifies the
//! process, semantic key window, and per-display front position before it
//! says `activated: true`.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use core_graphics::display::CGDisplay;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{DesktopLease, Tool, ToolDef},
};
use objc2::rc::Retained;
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
use serde_json::{json, Value};

use crate::ax::bindings::raise_exact_window_of_pid;
use crate::ax::exact_target::AxWindowId;
use crate::windows::{overlap_area, WindowBounds, WindowInfo};

pub struct BringToFrontTool;

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

const VERIFY_TIMEOUT: Duration = Duration::from_millis(900);
const VERIFY_POLL: Duration = Duration::from_millis(20);
const VERIFY_STABLE: Duration = Duration::from_millis(100);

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

/// Whether the kernel has `pid`. `EPERM` still proves the process exists.
fn process_exists(pid: i32) -> bool {
    pid > 0
        && (unsafe { libc::kill(pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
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
    let deadline = Instant::now() + grace;
    loop {
        if let Some(app) = lookup() {
            return Ok(app);
        }
        if !alive() {
            return Err(AppMissing::Exited);
        }
        if Instant::now() >= deadline {
            return Err(AppMissing::NotAnApplication);
        }
        std::thread::sleep(poll);
    }
}

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "bring_to_front".into(),
        description: "Persistently activate an app and leave it in the foreground. Most input \
             does not need this; use it only for a focus-proxy surface that must remain \
             foreground across interactions. With window_id, success means the exact ordinary \
             macOS window was independently verified as the frontmost process's focused window \
             and the front window of that process on the display it sits on. \
             `exact_window_effect.frontmost_ordinary` additionally reports whether it is first \
             in the global WindowServer layer-0 order; another application (an always-raised \
             utility window, another display's front window) can hold that spot without the \
             requested window losing keyboard focus, so it is reported and not required. \
             `exact_window_effect.unobstructed` is false when another ordinary (layer-0) window \
             lies over part of the target, and `observed.occluding_window` names the frontmost \
             one. It may intercept desktop pointer input at a covered point, even after a \
             verified activation. Request acceptance alone is reported as a partial \
             result, never as activation. This DOES steal foreground and does NOT restore the \
             previously frontmost application."
            .into(),
        input_schema: json!({
            "type": "object",
            "required": ["pid"],
            "properties": {
                "pid": { "type": "integer", "description": "Process ID of the app to activate." },
                "window_id": { "type": "integer", "description": "CGWindowID to verify as the focused, frontmost window. Omit to activate the app only." }
            },
            "additionalProperties": false,
        }),
        read_only: false,
        destructive: false,
        idempotent: true,
        open_world: false,
    })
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
    focused_window: Option<AxWindowId>,
    frontmost_ordinary_window_id: Option<u32>,
    process_front_window_on_display: Option<u32>,
    target_visible_ordinary: bool,
    occluder: Option<Occluder>,
}

impl ExactWindowObservation {
    fn focused_window_id(self) -> Option<u32> {
        self.focused_window.map(|window| window.own)
    }

    fn key_target_for(self, window_id: u32) -> u32 {
        match self.focused_window {
            Some(focused) if focused.is(window_id) => focused.own,
            _ => window_id,
        }
    }

    fn matches_target_or_attached_sheet(self, candidate: Option<u32>, window_id: u32) -> bool {
        let Some(candidate) = candidate else {
            return false;
        };
        candidate == window_id
            || self
                .focused_window
                .is_some_and(|focused| focused.covers_window(candidate, window_id))
    }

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
        self.focused_window
            .is_some_and(|window| window.is(window_id))
    }

    fn exact_window_front_in_process_on_display(self, window_id: u32) -> bool {
        self.target_visible_ordinary
            && self.matches_target_or_attached_sheet(self.process_front_window_on_display, window_id)
    }

    fn exact_window_frontmost_ordinary(self, window_id: u32) -> bool {
        self.target_visible_ordinary
            && self.matches_target_or_attached_sheet(self.frontmost_ordinary_window_id, window_id)
    }

    fn exact_window_unobstructed(self) -> bool {
        self.target_visible_ordinary && self.occluder.is_none()
    }

    fn exact_postcondition(self, pid: i32, window_id: u32) -> bool {
        self.process_activated(pid)
            && self.exact_window_focused(window_id)
            && self.exact_window_front_in_process_on_display(window_id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExactOutcome {
    Activated,
    Partial,
    Failed,
}

fn classify_exact_outcome(
    request_accepted: bool,
    pid: i32,
    window_id: u32,
    observation: ExactWindowObservation,
) -> ExactOutcome {
    if observation.exact_postcondition(pid, window_id) {
        ExactOutcome::Activated
    } else if request_accepted
        || observation.process_activated(pid)
        || observation.exact_window_focused(window_id)
        || observation.exact_window_front_in_process_on_display(window_id)
    {
        ExactOutcome::Partial
    } else {
        ExactOutcome::Failed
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

fn front_window_of_process_on_target_display(
    windows: &[WindowInfo],
    displays: &[WindowBounds],
    pid: i32,
    window_id: u32,
) -> Option<u32> {
    let target = windows.iter().find(|w| w.window_id == window_id)?;
    let target_display = display_holding(&target.bounds, displays);
    windows
        .iter()
        .filter(|window| {
            window.pid == pid && display_holding(&window.bounds, displays) == target_display
        })
        .max_by_key(|window| window.z_index)
        .map(|window| window.window_id)
}

/// The frontmost layer-0 window above `window_id` that overlaps it, from the
/// same window list the desktop pointer guard reads. Bounds alone cannot tell
/// whether it takes pointer events, so it is reported as a possible
/// obstruction. An active modal sheet attached above `window_id` is part of the
/// target window's own modal surface rather than an external occluder.
fn occluding_window(
    windows: &[WindowInfo],
    window_id: u32,
    focused_window: Option<AxWindowId>,
) -> Option<Occluder> {
    let target = windows.iter().find(|w| w.window_id == window_id)?;
    windows
        .iter()
        .filter(|w| {
            w.window_id != window_id
                && w.z_index > target.z_index
                && !focused_window
                    .is_some_and(|focused| focused.covers_window(w.window_id, window_id))
                && overlap_area(&w.bounds, &target.bounds) > 0.0
        })
        .max_by_key(|w| w.z_index)
        .map(|w| Occluder {
            pid: w.pid,
            window_id: w.window_id,
        })
}

fn observe_exact_window(pid: i32, window_id: u32) -> ExactWindowObservation {
    let mut windows = crate::windows::visible_windows();
    windows.retain(|window| !crate::cursor::overlay::is_overlay_window(window.window_id));
    let target_visible_ordinary = windows
        .iter()
        .any(|window| window.pid == pid && window.window_id == window_id && window.layer == 0);
    let frontmost_ordinary_window_id = windows
        .iter()
        .max_by_key(|window| window.z_index)
        .map(|window| window.window_id);
    let process_front_window_on_display = front_window_of_process_on_target_display(
        &windows,
        &active_display_bounds(),
        pid,
        window_id,
    );
    let focused_window = crate::ax::bindings::focused_window_id_of_pid(pid);
    ExactWindowObservation {
        workspace_frontmost_pid: crate::apps::frontmost_pid(),
        front_process_matches_target: crate::input::skylight::front_process_matches(pid, window_id),
        focused_window,
        frontmost_ordinary_window_id,
        process_front_window_on_display,
        target_visible_ordinary,
        occluder: occluding_window(&windows, window_id, focused_window),
    }
}

fn already_front(observation: ExactWindowObservation, pid: i32, window_id: u32) -> bool {
    observation.exact_postcondition(pid, window_id)
        && observation.exact_window_frontmost_ordinary(window_id)
        && observation
            .workspace_frontmost_pid
            .is_none_or(|front| front == pid)
}

/// The early return for a window that is already front. Every read in an
/// observation is WindowServer or AX state, so AppKit can still hold another
/// app active (as during a relaunch), and AX focus can hold while the NSWindow
/// is not key, which leaves native menu commands disabled. `request` asks for
/// both again; the observation after it must still be already front, or the
/// caller takes the full activation path.
fn confirm_already_front(
    pid: i32,
    window_id: u32,
    mut observe: impl FnMut() -> ExactWindowObservation,
    request: impl FnOnce(u32) -> bool,
) -> Option<(bool, ExactWindowObservation)> {
    let initial = observe();
    if !already_front(initial, pid, window_id) {
        return None;
    }
    let request_accepted = request(initial.key_target_for(window_id));
    let confirmed = observe();
    already_front(confirmed, pid, window_id).then_some((request_accepted, confirmed))
}

fn wait_for_exact_window(pid: i32, window_id: u32) -> ExactWindowObservation {
    let deadline = Instant::now() + VERIFY_TIMEOUT;
    let mut stable_since = None;
    let mut observation;
    loop {
        let now = Instant::now();
        observation = observe_exact_window(pid, window_id);
        if observation.exact_postcondition(pid, window_id) {
            let since = stable_since.get_or_insert(now);
            if now.duration_since(*since) >= VERIFY_STABLE {
                return observation;
            }
        } else {
            stable_since = None;
        }
        if now >= deadline {
            return observation;
        }
        std::thread::sleep(VERIFY_POLL);
    }
}

fn resolve_key_target(pid: i32, window_id: u32) -> u32 {
    crate::ax::bindings::focused_window_id_of_pid(pid)
        .filter(|focused| focused.is(window_id))
        .map_or(window_id, |focused| focused.own)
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
    let key_target = resolve_key_target(pid, window_id);
    crate::input::skylight::set_front_process_persistently(pid, key_target);
    crate::input::skylight::make_exact_window_key(pid, key_target);
    unsafe {
        app.activateWithOptions(NSApplicationActivationOptions::NSApplicationActivateAllWindows)
    };
    if key_target == window_id {
        raise_exact_window_of_pid(pid, window_id);
    }
    wait_for_exact_window(pid, window_id).exact_postcondition(pid, window_id)
}

/// Ask `pid` to take activation back through Cocoa after a foreground action
/// that activated another app with [`activate_exact_window_blocking`]. Only
/// the app's own key window comes forward. Best effort: macOS may refuse an
/// activation requested by a background process.
pub(crate) fn reactivate_application(pid: i32) -> bool {
    let Ok(app) = running_application(pid) else {
        return false;
    };
    unsafe { app.activateWithOptions(NSApplicationActivationOptions::empty()) }
}

fn exact_result(
    pid: i32,
    window_id: u32,
    path: &'static str,
    request_accepted: bool,
    observation: ExactWindowObservation,
) -> ToolResult {
    let outcome = classify_exact_outcome(request_accepted, pid, window_id, observation);
    let activated = outcome == ExactOutcome::Activated;
    let process_activated = observation.process_activated(pid);
    let frontmost_pid = observation.frontmost_pid(pid);
    let exact_window_focused = observation.exact_window_focused(window_id);
    let exact_window_front_on_display =
        observation.exact_window_front_in_process_on_display(window_id);
    let exact_window_frontmost_ordinary = observation.exact_window_frontmost_ordinary(window_id);
    let unobstructed = observation.exact_window_unobstructed();
    let status = match outcome {
        ExactOutcome::Activated => "activated",
        ExactOutcome::Partial => "partial",
        ExactOutcome::Failed => "failed",
    };
    let structured = json!({
        "status": status,
        "code": if activated { "bring_to_front_exact_window_verified" } else { "bring_to_front_exact_window_unverified" },
        "pid": pid,
        "window_id": window_id,
        "activated": activated,
        "path": path,
        "request_accepted": request_accepted,
        "process_activated": process_activated,
        "exact_window_effect": {
            "verified": activated,
            "focused": exact_window_focused,
            "front_in_process_on_display": exact_window_front_on_display,
            "frontmost_ordinary": exact_window_frontmost_ordinary,
            "target_visible_ordinary": observation.target_visible_ordinary,
            "unobstructed": unobstructed,
        },
        "observed": {
            "frontmost_pid": frontmost_pid,
            "workspace_frontmost_pid": observation.workspace_frontmost_pid,
            "front_process_matches_target": observation.front_process_matches_target,
            "focused_window_id": observation.focused_window_id(),
            "frontmost_ordinary_window_id": observation.frontmost_ordinary_window_id,
            "process_front_window_on_display": observation.process_front_window_on_display,
            "occluding_window": observation.occluder.map(|occluder| json!({
                "pid": occluder.pid,
                "window_id": occluder.window_id,
            })),
        }
    });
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
             front_in_process_on_display={exact_window_front_on_display})."
        ))
        .with_structured(structured)
    }
}

#[async_trait]
impl Tool for BringToFrontTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        crate::focus_arbiter::note_intentional();
        let pid = match args.get("pid").and_then(Value::as_i64) {
            Some(p) => match libc::pid_t::try_from(p) {
                Ok(pid) => pid,
                Err(_) => {
                    return ToolResult::error(format!(
                        "bring_to_front: `pid` {p} is out of range for a process identifier."
                    ))
                    .with_structured(json!({
                        "code": "bring_to_front_pid_out_of_range",
                        "pid": p,
                    }));
                }
            },
            None => return ToolResult::error("Missing required integer field: pid"),
        };
        let window_id = match args.get("window_id") {
            Some(value) => match value.as_i64().and_then(|value| u32::try_from(value).ok()) {
                Some(window_id) if window_id != 0 => Some(window_id),
                _ => {
                    return ToolResult::error("bring_to_front: window_id is out of range")
                        .with_structured(json!({
                            "code": "bring_to_front_window_id_out_of_range",
                            "pid": pid,
                            "window_id": value,
                            "activated": false,
                            "request_accepted": false,
                        }));
                }
            },
            None => None,
        };

        // Activation, the own-process main-queue raise and the verification
        // poll all block; keep them off the async worker. The worker keeps the
        // desktop lease, so a cancelled call cannot hand the lane on early.
        let lease = DesktopLease::current();
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            Self::activate_blocking(pid, window_id)
        })
        .await
        .unwrap_or_else(|error| {
            ToolResult::error(format!("bring_to_front: activation worker failed: {error}"))
        })
    }
}

impl BringToFrontTool {
    fn activate_blocking(pid: i32, window_id: Option<u32>) -> ToolResult {
        let app = match running_application(pid) {
            Ok(app) => app,
            Err(missing) => return missing.result(pid),
        };

        if let Some(window_id) = window_id {
            let Some(window) = crate::windows::window_info_by_id(window_id) else {
                return ToolResult::error(format!(
                    "bring_to_front: window_id {window_id} is stale or unknown."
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
                    "bring_to_front: window_id {window_id} is owned by pid {}, not pid {pid}.",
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

            if let Some((request_accepted, confirmed)) = confirm_already_front(
                pid,
                window_id,
                || observe_exact_window(pid, window_id),
                |key_target| {
                    let native_key_requested =
                        crate::input::skylight::make_exact_window_key(pid, key_target);
                    let cocoa_accepted =
                        unsafe { app.activateWithOptions(NSApplicationActivationOptions::empty()) };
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
            let key_target = resolve_key_target(pid, window_id);
            let skylight_process_accepted =
                crate::input::skylight::set_front_process_persistently(pid, key_target);
            let skylight_exact_accepted =
                crate::input::skylight::make_exact_window_key(pid, key_target);
            let cocoa_accepted = unsafe {
                app.activateWithOptions(
                    NSApplicationActivationOptions::NSApplicationActivateAllWindows,
                )
            };
            let ax_window_requested = if key_target == window_id {
                raise_exact_window_of_pid(pid, window_id)
            } else {
                false
            };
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
                wait_for_exact_window(pid, window_id),
            );
        }

        let request_accepted = unsafe {
            app.activateWithOptions(NSApplicationActivationOptions::NSApplicationActivateAllWindows)
        };
        let deadline = Instant::now() + VERIFY_TIMEOUT;
        let activated = loop {
            if crate::apps::frontmost_pid() == Some(pid) {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(VERIFY_POLL);
        };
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
        let result = BringToFrontTool::activate_blocking(pid, None);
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
            focused_window: focused_window_id.map(AxWindowId::window),
            frontmost_ordinary_window_id,
            process_front_window_on_display: frontmost_ordinary_window_id,
            target_visible_ordinary,
            occluder: None,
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
            focused_window: focused_window_id.map(AxWindowId::window),
            frontmost_ordinary_window_id: global_front_window_id,
            process_front_window_on_display,
            target_visible_ordinary: true,
            occluder: None,
        }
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

    fn window(window_id: u32, pid: i32, z_index: usize, x: f64) -> WindowInfo {
        WindowInfo {
            window_id,
            pid,
            app_name: "Target".into(),
            title: format!("window {window_id}"),
            bounds: WindowBounds {
                x,
                y: 100.0,
                width: 800.0,
                height: 600.0,
            },
            layer: 0,
            z_index: Some(z_index),
            is_on_screen: true,
            current_space_id: None,
            on_current_space: Some(true),
            space_ids: None,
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
        // the whole VERIFY_TIMEOUT.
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
            let result = BringToFrontTool.invoke(json!({ "pid": pid })).await;
            let elapsed = started.elapsed();
            let ticks_during = ticks.load(Ordering::Relaxed);
            ticker.abort();
            (result, elapsed, ticks_during)
        });
        let structured = result.structured_content.expect("structured result");
        assert_eq!(structured["code"], "bring_to_front_process_unverified");
        assert!(elapsed >= VERIFY_TIMEOUT, "poll ended early: {elapsed:?}");
        // One worker thread: a blocked invoke lets the ticker run zero times.
        assert!(
            ticks_during >= 20,
            "async worker stalled: {ticks_during} ticks in {elapsed:?}"
        );
        // A call cancelled mid-activation keeps the desktop lane until its
        // worker stops.
        let lane_wait = runtime.block_on(async {
            let call = cua_driver_core::tool::DesktopCall::acquire().await.unwrap();
            let invoke = call.scope(BringToFrontTool.invoke(json!({ "pid": pid })));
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
            lane_wait >= VERIFY_TIMEOUT / 2,
            "lane handed on while the worker still ran: {lane_wait:?}"
        );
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
    fn a_window_that_loses_the_front_during_the_requests_takes_the_full_path() {
        let front = contested_observation(Some(7), Some(7), Some(7));
        let sibling_on_top = contested_observation(Some(7), Some(8), Some(8));

        let mut reads = [front, sibling_on_top].into_iter();
        let mut requested = false;
        let confirmed = confirm_already_front(
            42,
            7,
            || reads.next().unwrap(),
            |key_target| {
                assert_eq!(key_target, 7);
                requested = true;
                true
            },
        );
        assert_eq!(confirmed, None);
        assert!(requested);

        let mut reads = [front, front].into_iter();
        assert_eq!(
            confirm_already_front(42, 7, || reads.next().unwrap(), |_| true),
            Some((true, front))
        );

        let mut requested = false;
        assert_eq!(
            confirm_already_front(
                42,
                7,
                || sibling_on_top,
                |_| {
                    requested = true;
                    true
                }
            ),
            None
        );
        assert!(
            !requested,
            "a window that is not front sends no early requests"
        );
    }

    #[test]
    fn another_applications_window_on_top_does_not_unverify_the_reveal() {
        let contested = contested_observation(Some(7), Some(900), Some(7));
        assert_eq!(
            classify_exact_outcome(true, 42, 7, contested),
            ExactOutcome::Activated
        );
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
        let target = window(7, 42, 10, 100.0);
        let covering = |z_index| window(400, 200, z_index, 300.0);
        assert_eq!(
            occluding_window(&[target.clone(), covering(20)], 7, None),
            Some(Occluder {
                pid: 200,
                window_id: 400
            })
        );
        // Below the target.
        assert_eq!(occluding_window(&[target.clone(), covering(5)], 7, None), None);
        // Front, but on the other display.
        assert_eq!(
            occluding_window(&[target.clone(), window(400, 200, 20, 2000.0)], 7, None),
            None
        );
        // The frontmost of several wins.
        assert_eq!(
            occluding_window(
                &[target.clone(), covering(20), window(500, 300, 30, 500.0)],
                7,
                None,
            ),
            Some(Occluder {
                pid: 300,
                window_id: 500
            })
        );
        // A target that is not on screen has no occluder to report.
        assert_eq!(occluding_window(&[covering(20)], 7, None), None);
        // An active modal sheet attached above the target is not an occluder,
        // while an unrelated window overlapping above it still is.
        let sheet = window(70, 42, 20, 150.0);
        assert_eq!(
            occluding_window(
                &[target.clone(), sheet.clone()],
                7,
                Some(AxWindowId::sheet(70, 7)),
            ),
            None
        );
        assert_eq!(
            occluding_window(
                &[target, sheet, covering(30)],
                7,
                Some(AxWindowId::sheet(70, 7)),
            ),
            Some(Occluder {
                pid: 200,
                window_id: 400
            })
        );
    }

    #[test]
    fn a_sibling_window_of_the_same_application_in_front_is_only_partial() {
        assert_eq!(
            classify_exact_outcome(
                true,
                42,
                7,
                contested_observation(Some(7), Some(8), Some(8))
            ),
            ExactOutcome::Partial
        );
    }

    #[test]
    fn a_sibling_in_front_on_another_display_leaves_the_target_front_where_it_sits() {
        let windows = vec![window(7, 42, 10, 100.0), window(8, 42, 30, 2000.0)];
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
            window(7, 42, 10, 100.0),
            window(8, 42, 30, 500.0),
            window(9, 99, 40, 200.0),
        ];
        assert_eq!(
            front_window_of_process_on_target_display(&windows, &side_by_side_displays(), 42, 7),
            Some(8)
        );
    }

    #[test]
    fn without_display_bounds_every_window_of_the_process_competes() {
        let windows = vec![window(7, 42, 10, 100.0), window(8, 42, 30, 2000.0)];
        assert_eq!(
            front_window_of_process_on_target_display(&windows, &[], 42, 7),
            Some(8)
        );
    }

    #[test]
    fn exact_success_requires_process_focus_and_front_position_on_its_display() {
        assert_eq!(
            classify_exact_outcome(
                true,
                42,
                7,
                observation(Some(9), Some(true), Some(7), Some(7), true),
            ),
            ExactOutcome::Activated
        );
        for incomplete in [
            observation(Some(42), Some(false), Some(7), Some(7), true),
            observation(Some(42), Some(true), Some(8), Some(7), true),
            observation(Some(42), Some(true), Some(7), Some(8), true),
            observation(Some(42), Some(true), Some(7), Some(7), false),
        ] {
            assert_eq!(
                classify_exact_outcome(true, 42, 7, incomplete),
                ExactOutcome::Partial
            );
        }
    }

    #[test]
    fn process_oracle_falls_back_to_workspace_only_when_skylight_is_unavailable() {
        assert_eq!(
            classify_exact_outcome(
                true,
                42,
                7,
                observation(Some(42), None, Some(7), Some(7), true),
            ),
            ExactOutcome::Activated
        );
        assert_eq!(
            classify_exact_outcome(
                true,
                42,
                7,
                observation(Some(9), None, Some(7), Some(7), true),
            ),
            ExactOutcome::Partial
        );
    }

    #[test]
    fn request_acceptance_or_z_order_alone_is_only_partial() {
        assert_eq!(
            classify_exact_outcome(
                true,
                42,
                7,
                observation(Some(42), Some(true), Some(8), Some(7), true),
            ),
            ExactOutcome::Partial
        );
        assert_eq!(
            classify_exact_outcome(
                false,
                42,
                7,
                observation(None, Some(false), None, Some(7), true),
            ),
            ExactOutcome::Partial
        );
    }

    #[test]
    fn no_request_and_no_observed_effect_is_failed() {
        assert_eq!(
            classify_exact_outcome(
                false,
                42,
                7,
                observation(Some(9), Some(false), Some(8), Some(8), true),
            ),
            ExactOutcome::Failed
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
        assert_eq!(structured["exact_window_effect"]["verified"], true);
    }
    #[test]
    fn attached_modal_sheet_satisfies_parent_window_postcondition_and_already_front() {
        // Sheet 70 attached to parent window 43 (e.g. NSOpenPanel over VS Code).
        let with_sheet = ExactWindowObservation {
            workspace_frontmost_pid: Some(42),
            front_process_matches_target: Some(true),
            focused_window: Some(AxWindowId::sheet(70, 43)),
            frontmost_ordinary_window_id: Some(70),
            process_front_window_on_display: Some(70),
            target_visible_ordinary: true,
            occluder: None,
        };
        assert!(already_front(with_sheet, 42, 43));
        assert_eq!(
            classify_exact_outcome(true, 42, 43, with_sheet),
            ExactOutcome::Activated
        );
        let structured = exact_result(42, 43, "already_front", true, with_sheet)
            .structured_content
            .expect("structured result");
        assert_eq!(structured["activated"], true);
        assert_eq!(structured["exact_window_effect"]["focused"], true);
        assert_eq!(
            structured["exact_window_effect"]["front_in_process_on_display"],
            true
        );
        assert_eq!(
            structured["exact_window_effect"]["frontmost_ordinary"],
            true
        );
        // Wire schema preserves focused_window_id as the sheet's own CGWindowID.
        assert_eq!(structured["observed"]["focused_window_id"], 70);

        // confirm_already_front must keep native key focus on the sheet (70),
        // not fight it by targeting the parent window (43).
        let mut key_targets = Vec::new();
        let confirmed = confirm_already_front(
            42,
            43,
            || with_sheet,
            |target| {
                key_targets.push(target);
                true
            },
        );
        assert_eq!(confirmed, Some((true, with_sheet)));
        assert_eq!(key_targets, vec![70]);

        // Focused parent window (43) does NOT satisfy a request targeting sheet 70.
        let parent_focused = ExactWindowObservation {
            focused_window: Some(AxWindowId::window(43)),
            frontmost_ordinary_window_id: Some(43),
            process_front_window_on_display: Some(43),
            ..with_sheet
        };
        assert!(!already_front(parent_focused, 42, 70));
        assert_eq!(
            classify_exact_outcome(true, 42, 70, parent_focused),
            ExactOutcome::Partial
        );
    }

    #[test]
    fn nested_modal_sheet_satisfies_root_and_intermediate_sheet_but_rejects_sibling_or_parent_above() {
        // GoToWindow 82 -> NSOpenPanel 70 -> MainWindow 43.
        let nested = ExactWindowObservation {
            workspace_frontmost_pid: Some(42),
            front_process_matches_target: Some(true),
            focused_window: Some(AxWindowId::nested_sheet(82, &[70], 43)),
            frontmost_ordinary_window_id: Some(82),
            process_front_window_on_display: Some(82),
            target_visible_ordinary: true,
            occluder: None,
        };
        for target in [43, 70, 82] {
            assert!(already_front(nested, 42, target), "target {target}");
            assert_eq!(
                classify_exact_outcome(true, 42, target, nested),
                ExactOutcome::Activated,
                "target {target}"
            );
        }
        // Sibling window 99 is still rejected.
        assert!(!already_front(nested, 42, 99));
        assert_eq!(
            classify_exact_outcome(true, 42, 99, nested),
            ExactOutcome::Partial
        );

        // Parent window 43 sitting in front of sheet 70 does NOT satisfy sheet 70.
        let parent_in_front = ExactWindowObservation {
            frontmost_ordinary_window_id: Some(43),
            process_front_window_on_display: Some(43),
            ..nested
        };
        assert!(!parent_in_front.exact_window_front_in_process_on_display(70));
        assert!(!parent_in_front.exact_window_frontmost_ordinary(70));
        assert_eq!(
            classify_exact_outcome(true, 42, 70, parent_in_front),
            ExactOutcome::Partial
        );
    }
}

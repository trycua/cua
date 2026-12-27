// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The answers of `bring_to_front`.

use super::answer;
use crate::{
    engine::activate::{
        ActivateFault, Activation, AppActivation, AppWindows, Outcome, WindowActivation,
    },
    os_backend::ActivateWindow,
    protocol::ToolResult,
};
use serde_json::{json, Value};

fn refused(text: impl Into<String>, facts: Value) -> ToolResult {
    ToolResult::error(text.into()).with_structured(facts)
}

/// Nothing was activated. `pid` and `window` are what the call named.
pub(crate) fn activate_fault(target: (u32, Option<u64>), fault: &ActivateFault) -> (String, Value) {
    let (pid, window) = target;
    let id = window.unwrap_or_default();
    let mut facts = json!({"pid": pid, "activated": false, "request_accepted": false});
    if window.is_some() {
        facts["window_id"] = json!(window);
    }
    let (code, message) = match *fault {
        ActivateFault::ProcessNotFound => (
            "pid_not_found",
            format!("no running application for pid {pid} (process not found or exited)."),
        ),
        ActivateFault::NotAnApplication => (
            "pid_not_application",
            format!("pid {pid} is running but is not a registered application."),
        ),
        ActivateFault::WindowNotFound => (
            "window_not_found",
            format!("window_id {id} is stale or unknown; call list_windows for a current one."),
        ),
        ActivateFault::WindowOwnedBy(owner) => {
            facts["owner_pid"] = json!(owner);
            (
                "window_pid_mismatch",
                format!(
                    "window_id {id} is owned by pid {owner}, not pid {pid}; call list_windows for \
                     a current pair."
                ),
            )
        }
        ActivateFault::NotOrdinary(layer) => {
            facts["layer"] = json!(layer);
            (
                "window_not_ordinary",
                format!("window_id {id} is layer {layer}, not an ordinary layer-0 window."),
            )
        }
        ActivateFault::NoWindow => (
            "no_window",
            format!("no window_id given and no windows found for pid {pid}."),
        ),
    };
    facts["code"] = json!(format!("bring_to_front_{code}"));
    (format!("bring_to_front: {message}"), facts)
}

pub(crate) fn activation(target: &ActivateWindow, activation: Activation) -> ToolResult {
    match activation {
        Activation::X11 { window, prior } => answer(
            format!("✅ Brought window {window} to front (X11 _NET_ACTIVE_WINDOW)."),
            json!({"window_id": window, "prior_active": prior, "platform": "linux"}),
        ),
        Activation::Wayland { window } => answer(
            format!("Brought Wayland window {window} to front."),
            json!({"window_id": window, "platform": "linux", "session": "wayland"}),
        ),
        Activation::Seat { by_user } => {
            const SENT: &str =
                "Dispatched exact-target Hyprland input; application effect is unverifiable.";
            if by_user {
                answer(
                    format!(
                        "{SENT} Admitted by the user's hyprland-apps.txt, not qualified by Cua."
                    ),
                    json!({"ok": true, "admission": "user"}),
                )
            } else {
                answer(SENT, Value::Null)
            }
        }
        Activation::Win32 {
            window,
            before,
            now,
            raised,
            restored,
        } => {
            let pid = target.pid;
            let mut facts = json!({
                "previous_fg_hwnd": format!("0x{before:x}"),
                "now_fg_hwnd": format!("0x{now:x}"),
                "target_hwnd": format!("0x{window:x}"),
                "landed_on_target": now == window,
                "raised": raised,
                "restored": restored,
            });
            if now == window {
                return answer(
                    format!(
                        "✅ bring_to_front: pid {pid} hwnd 0x{window:x} is now foreground (was \
                         0x{before:x})."
                    ),
                    facts,
                );
            }
            facts["code"] = json!("foreground_unavailable");
            facts["effect"] = json!("refused");
            facts["pid"] = json!(pid);
            facts["window_id"] = json!(window);
            facts["actual_foreground_window_id"] = json!(now);
            const INSTEAD: &str =
                "Act by element_token in the background, or ask the user to bring it to the front.";
            refused(
                if raised {
                    format!(
                        "bring_to_front: exact target hwnd 0x{window:x} was raised in z-order, but \
                         Windows kept foreground on hwnd 0x{now:x}; foreground activation failed. \
                         {INSTEAD}"
                    )
                } else {
                    format!(
                        "bring_to_front could neither focus nor raise target 0x{window:x} (current \
                         foreground 0x{now:x}). {INSTEAD}"
                    )
                },
                facts,
            )
        }
        Activation::MacWindow(seen) => mac_window(&seen),
        Activation::MacApp(seen) => mac_app(target.pid, seen),
    }
}

fn mac_window(done: &WindowActivation) -> ToolResult {
    let (pid, window) = (done.target.pid.0, done.target.window.0);
    let WindowActivation {
        path,
        accepted,
        seen,
        minimized,
        timed_out,
        ..
    } = *done;
    let front = done.front();
    let activated = done.landed();
    let docked = minimized.now == Some(true);
    let mut facts = json!({
        "status": done.outcome().as_str(),
        "code": if activated {
            "bring_to_front_exact_window_verified"
        } else if docked {
            "bring_to_front_window_still_minimized"
        } else {
            "bring_to_front_exact_window_unverified"
        },
        "pid": pid,
        "window_id": window,
        "activated": activated,
        "path": path,
        "request_accepted": accepted,
        "process_activated": front.process_activated,
        "minimized": minimized.now,
        "unminimized": minimized.restored,
        "timed_out": timed_out,
        "exact_window_effect": {
            "verified": activated,
            "process_activated": front.process_activated,
            "focused": front.focused,
            "front_in_process_on_display": front.front_in_process,
            "frontmost_ordinary": seen.is_frontmost(window),
            "target_visible_ordinary": seen.visible,
            "unobstructed": seen.visible && seen.occluder.is_none(),
            "timed_out": timed_out,
        },
        "observed": {
            "frontmost_pid": seen.front_pid(pid),
            "workspace_frontmost_pid": seen.workspace_pid,
            "front_process_matches_target": seen.owner_in_front,
            "focused_window_id": seen.focused,
            "frontmost_ordinary_window_id": seen.frontmost,
            "process_front_window_on_display": seen.first_of_process,
            "occluding_window": seen.occluder.map(|over| {
                let (pid, window) = over.key();
                json!({"pid": pid, "window_id": window})
            }),
        }
    });
    let failing = done.failing();
    if !failing.is_empty() {
        facts["failing_predicates"] = json!(failing);
    }
    if activated {
        let mut text = format!("Brought exact window {window} for pid {pid} to the foreground.");
        if minimized.restored {
            text.push_str(" It was minimized and has been restored from the Dock.");
        }
        if let Some((pid, window)) = seen.occluder.map(|over| over.key()) {
            text.push_str(&format!(
                " Window {window} of pid {pid} lies over part of it and may intercept desktop \
                 pointer input at a covered point."
            ));
        }
        return answer(text, facts);
    }
    let process = front.process_activated;
    let text = if docked {
        format!(
            "bring_to_front: window {window} of pid {pid} is still minimized in the Dock: the app \
             did not restore it (process_activated={process})."
        )
    } else {
        format!(
            "bring_to_front: exact window {window} for pid {pid} was not verified as the \
             frontmost process's focused window and the front window of that process on its \
             display (request_accepted={accepted}, process_activated={process}, focused={}, \
             front_in_process_on_display={}, timed_out={timed_out}, failing={}).",
            front.focused,
            front.front_in_process,
            failing.join(",")
        )
    };
    refused(text, facts)
}

fn mac_app(pid: u32, done: AppActivation) -> ToolResult {
    let AppActivation {
        accepted,
        frontmost,
        windows,
    } = done;
    let (code, said) = mac_app_outcome(pid, frontmost, windows);
    let seen = windows.unwrap_or_default();
    let activated = said.is_ok();
    let facts = json!({
        "status": if activated {
            Outcome::Activated.as_str()
        } else if accepted || frontmost {
            Outcome::Partial.as_str()
        } else {
            Outcome::Failed.as_str()
        },
        "code": format!("bring_to_front_{code}"),
        "pid": pid,
        "window_id": Value::Null,
        "activated": activated,
        "path": "cocoa",
        "request_accepted": accepted,
        "process_activated": frontmost,
        "visible_windows": windows.map(|windows| windows.visible),
        "minimized_windows": seen.minimized,
        "unminimized": seen.restored.is_some(),
        "unminimized_window_id": seen.restored,
    });
    match said {
        Ok(text) => answer(text, facts),
        Err(why) => refused(
            format!("bring_to_front: pid {pid} {why} (request_accepted={accepted})."),
            facts,
        ),
    }
}

/// An app that stayed frontmost and shows a window is in front. So is one that
/// has no window to show, as far as it says: activating it was the whole job.
fn mac_app_outcome(
    pid: u32,
    frontmost: bool,
    windows: Option<AppWindows>,
) -> (&'static str, Result<String, String>) {
    let Some(seen) = windows else {
        return ("process_unverified", Err("did not become frontmost".into()));
    };
    if !frontmost {
        return ("process_unverified", Err("did not stay frontmost".into()));
    }
    let docked = seen.minimized.unwrap_or(0);
    if seen.visible > 0 {
        let text = match seen.restored {
            Some(window) => format!(
                "Brought pid {pid} to the foreground and restored its minimized window {window} \
                 from the Dock."
            ),
            None => format!("Brought pid {pid} to the foreground."),
        };
        return ("process_verified", Ok(text));
    }
    if let Some(window) = seen.restored {
        let why = format!(
            "is frontmost and window {window} is no longer minimized, but no window of it is on \
             screen"
        );
        return ("window_not_visible", Err(why));
    }
    if docked > 0 && seen.awaited {
        let why = format!(
            "is frontmost but shows no window: an open one did not reach the screen, and {docked} \
             stay minimized in the Dock"
        );
        return ("window_not_visible", Err(why));
    }
    if docked > 0 {
        let why = format!("is frontmost but shows no window: {docked} still minimized in the Dock");
        return ("window_still_minimized", Err(why));
    }
    if seen.stuck {
        let why = "is frontmost but shows no window: whether its minimized window left the Dock \
                   could not be confirmed";
        return ("window_not_visible", Err(why.into()));
    }
    let but = if seen.awaited {
        "its open window is not on screen; it may be on another Space."
    } else if seen.minimized.is_some() {
        "it has no visible or minimized window to bring forward."
    } else {
        "it shows no window, and whether it has minimized ones could not be read."
    };
    (
        "process_verified",
        Ok(format!("Activated pid {pid}, but {but}")),
    )
}

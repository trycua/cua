// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure exact-target decisions for macOS-style background input (v1).
//!
//! Background mutation must carry one exact `(pid, CGWindowID)` target from
//! request to postcondition. The platform shell gathers fresh facts about that
//! target immediately before dispatch and asks this module for exactly one
//! decision: execute the requested route, or refuse with a stable
//! machine-readable reason. The shell never improvises a second actuator after
//! a refusal, and a sibling window's state can never confirm the requested
//! action.
//!
//! This module owns no platform objects and performs no I/O, so the complete
//! state-policy matrix is testable in ordinary CI.

use serde_json::{json, Value};

/// The canonical target key: the requested `(pid, CGWindowID)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExactWindowTarget {
    pub pid: i32,
    pub window_id: u32,
}

/// WindowServer's attribution of the requested CGWindowID, resolved
/// immediately before the decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowServerOwnership {
    /// The window exists and the requested pid owns it.
    SamePid,
    /// WindowServer has no record of the id — closed, stale, or fabricated.
    NotFound,
    /// The window exists but another process owns it (out-of-process panels).
    ForeignPid { owner_pid: i32 },
}

/// Whether an explicitly addressed element was proven to belong to the
/// requested window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElementAncestry {
    /// The action does not address a retained element.
    NotAddressed,
    /// The live element ascends to an AX window whose CGWindowID is the
    /// requested one.
    ProvenDescendant,
    /// The requested window's own AX subtree lists the element's container,
    /// but the element draws in a separate WindowServer window and names no
    /// window upward (a Mac Catalyst pop-up's menu). A semantic AX action
    /// reaches it; pointer and key input routed to the window do not.
    ProvenSemanticOnly,
    /// The live element ascends to a different window of the same process.
    OutsideTargetWindow,
    /// Ancestry could not be resolved (dead element, SPI failure). An address
    /// the shell cannot re-prove is not an exact target.
    Unproven,
}

/// Process-level Accessibility trust scope observed when a target refused
/// accessibility requests with `kAXErrorAPIDisabled`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessibilityDeniedScope {
    /// Process has per-application ("Choose Apps") trust, so the target app
    /// is either not selected or set to "Ask First" (not yet approved).
    PerApp,
    /// Process has no Accessibility trust at all.
    None,
    /// Process appears trusted for all applications, yet AX still returned
    /// `kAXErrorAPIDisabled` (for example after a mid-session revocation or
    /// TCC mismatch).
    AllApps,
}

/// Human-readable explanation for an `kAXErrorAPIDisabled` refusal given the
/// process's Accessibility trust scope. Shared between `get_window_state`
/// degradation notes and background-input refusals so both report the same
/// cause and recovery guidance.
pub fn accessibility_denied_explanation(scope: AccessibilityDeniedScope) -> &'static str {
    match scope {
        AccessibilityDeniedScope::PerApp => {
            "Accessibility is granted for selected applications only (per-app), so this app \
             is either not selected or set to Ask First (not yet approved) under System \
             Settings -> Privacy & Security -> System & App Protection Override"
        }
        AccessibilityDeniedScope::None => {
            "Accessibility is not granted for this process; grant Accessibility under System \
             Settings -> Privacy & Security -> Accessibility (or System & App Protection \
             Override)"
        }
        AccessibilityDeniedScope::AllApps => {
            "Accessibility appears granted for all applications, yet macOS still refused \
             this app with kAXErrorAPIDisabled (for example after a mid-session permission \
             change or TCC mismatch); re-check check_permissions"
        }
    }
}

/// The refusal for an app that denied accessibility, whether the gate saw it
/// or a request after the gate did. It advises no input route: fronting the
/// window does not grant access.
pub fn accessibility_denied_refusal(
    pid: i32,
    window_id: Option<u32>,
    scope: AccessibilityDeniedScope,
) -> BackgroundRefusal {
    let window = window_id.map_or(String::new(), |id| format!(" window {id}"));
    BackgroundRefusal {
        code: refusal_codes::ACCESSIBILITY_DENIED,
        reason: format!(
            "pid {pid}{window} refused accessibility (kAXErrorAPIDisabled): {}; background \
             input is refused and foreground escalation will not grant access",
            accessibility_denied_explanation(scope)
        ),
        advice: None,
    }
}

/// Fresh facts about one exact target, gathered by the platform shell.
///
/// Unknown facts must stay unknown: gatherers must not guess a value merely to
/// unlock a route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackgroundTargetFacts {
    pub window_server: WindowServerOwnership,
    /// The requested CGWindowID is claimed, through `_AXUIElementGetWindow`, by
    /// one of the application's fresh `AXWindows`, or by an `AXWindow` the app
    /// exposes as `AXChildren`, `AXFocusedWindow` or `AXMainWindow` while
    /// leaving it out of `AXWindows`. Only an exact id match counts. Absent
    /// means off-Space or AX-unresolved: observation-only.
    pub ax_window_present: bool,
    /// `AXMinimized` on the exact target window. `None` means the attribute
    /// could not be read — an unproven fact, which fails closed for pointer
    /// and keyboard routes (it never unlocks them).
    pub target_minimized: Option<bool>,
    /// `AXHidden` on the owning application. `None` fails closed like
    /// `target_minimized`.
    pub app_hidden: Option<bool>,
    /// Same-pid top-level windows, other than the target, that could receive
    /// process-scoped keyboard input (enumerated from WindowServer so an
    /// off-Space sibling that AX cannot see still counts; proven-minimized
    /// siblings are excluded because they cannot be the key window).
    pub competing_keyboard_destinations: usize,
    /// Ancestry proof for an explicitly addressed element, when one exists.
    pub element: ElementAncestry,
    /// The login session reports its screen as locked (macOS: the screen
    /// saver, display sleep or a lock put the session behind the lock
    /// screen). The lock screen owns input while this holds and every app's
    /// accessibility windows read as empty, so no route can reach the target.
    /// `false` when the platform cannot tell; the other facts then decide.
    pub screen_locked: bool,
    /// Gathered only while `screen_locked`, when accessibility reads as empty:
    /// WindowServer's on-screen list alone. `Some(n)` when the target is on
    /// screen and `n` other on-screen windows of the pid, on any layer, could
    /// hold its keys; `None` when the target is not on screen (minimized, hidden,
    /// another Space) or nothing was gathered.
    pub locked_on_screen_siblings: Option<usize>,
    /// The application did not answer an accessibility request within the
    /// messaging timeout: its main thread is busy or blocked. Every AX fact
    /// above then reads as missing, so without this the decision would blame
    /// the window (off-Space) or the element (outside the target window).
    /// `false` when the application answered or the platform cannot tell.
    pub app_unresponsive: bool,
    /// Accessibility explicitly refused requests for this target with
    /// `kAXErrorAPIDisabled` (for example an unselected or unapproved
    /// Ask-First app under macOS 27.3+ per-app Accessibility trust, or missing
    /// process-wide Accessibility trust). Outranks element and off-Space checks
    /// and never advises foreground escalation.
    pub accessibility_denied: Option<AccessibilityDeniedScope>,
}

/// The background action classes v1 distinguishes. Route order and trust are
/// documented in the plan's routing ladder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackgroundAction {
    /// Semantic AX action or value mutation on an exact element
    /// (`AXPress`, `AXConfirm`, selection, `AXValue`).
    AxSemantic,
    /// Window-local routed pointer (stamped CGWindowID; real pointer unmoved).
    WindowPointer,
    /// Process-scoped text insertion (AX selected-text write or CGEvent
    /// keystrokes) with a target-bound value readback.
    InsertText,
    /// Process-scoped key/hotkey without an action-specific verifier.
    GenericKey,
    /// Process-scoped keys whose transport first makes the exact target window
    /// the app's key window (in-app key-window records: no activation, no raise,
    /// the user's front window keeps key status) and hands key back after. A
    /// second same-pid window is then not a competing destination, because
    /// the keys are routed to the requested window explicitly. Callers use
    /// this only where that transport is available; otherwise they ask for
    /// `InsertText` / `GenericKey` and keep the fail-closed ambiguity guard.
    ExactWindowKeys,
}

impl BackgroundAction {
    fn is_pid_keyboard(self) -> bool {
        matches!(
            self,
            BackgroundAction::InsertText
                | BackgroundAction::GenericKey
                | BackgroundAction::ExactWindowKeys
        )
    }
}

/// Stable machine-readable refusal codes. These appear in structured tool
/// results; do not rename them without a compatibility review.
pub mod refusal_codes {
    pub const WINDOW_NOT_FOUND: &str = "window_not_found";
    pub const OWNER_PID_MISMATCH: &str = "owner_pid_mismatch";
    pub const OFF_SPACE_OR_AX_UNRESOLVED: &str = "off_space_or_ax_unresolved";
    pub const MINIMIZED_OR_HIDDEN: &str = "minimized_or_hidden_window";
    pub const SAME_PID_KEYBOARD_AMBIGUITY: &str = "same_pid_keyboard_ambiguity";
    pub const ELEMENT_OUTSIDE_TARGET_WINDOW: &str = "element_outside_target_window";
    pub const SCREEN_LOCKED: &str = "screen_locked";
    pub const APP_UNRESPONSIVE: &str = "app_unresponsive";
    pub const ACCESSIBILITY_DENIED: &str = "accessibility_denied";
}

/// Shown with every `screen_locked` refusal: what happened and how to keep it
/// from happening while an agent works. Never advises foreground input, which
/// would land on the lock screen.
pub const SCREEN_LOCKED_HINT: &str = "the screen is locked or showing the screen saver, \
     which also happens when the screen saver starts or the display sleeps with no password \
     required. While it lasts, macOS hides every app's windows from accessibility and sends \
     input to the lock screen, so Cua Driver refuses instead of acting; screenshots still \
     work. Wake and unlock the Mac, then retry. Cua Driver keeps the display awake for 10 \
     minutes after each tool call (CUA_DRIVER_KEEP_DISPLAY_AWAKE sets the seconds, 0 turns \
     it off), so this usually means the Mac sat idle between agent turns; running \
     `caffeinate -d` keeps it awake for longer";

/// A typed refusal: no actuator ran and none may run for this decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackgroundRefusal {
    pub code: &'static str,
    pub reason: String,
    /// The safe next route when one actually exists (advice for an explicit
    /// caller decision, never an implicit fallback).
    pub advice: Option<&'static str>,
}

/// Verification binding for an executed route: evidence is acceptable only
/// when it belongs to the exact requested window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetBoundVerification {
    pub window_id: u32,
}

/// One decision for one gathered-facts snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackgroundInputDecision {
    Execute {
        /// The only evidence source that may report `confirmed`.
        verification: TargetBoundVerification,
    },
    Refuse(BackgroundRefusal),
}

impl BackgroundInputDecision {
    pub fn is_execute(&self) -> bool {
        matches!(self, BackgroundInputDecision::Execute { .. })
    }
}

fn refuse(
    code: &'static str,
    reason: String,
    advice: Option<&'static str>,
) -> BackgroundInputDecision {
    BackgroundInputDecision::Refuse(BackgroundRefusal {
        code,
        reason,
        advice,
    })
}

/// Decide whether one background action may run against one exact target.
///
/// The rules encode the v1 state-policy matrix:
/// - a stale or foreign CGWindowID refuses every mutation;
/// - a target absent from fresh `AXWindows` (off-Space or AX-unresolved) is
///   observation-only;
/// - an addressed element must prove ancestry to the requested window for
///   every route, including semantic AX; an element proven only for semantic
///   AX (it draws in a window of its own) refuses every other route;
/// - semantic AX actions remain available for minimized/hidden targets;
/// - the routed pointer requires a visible (possibly occluded) target; and
/// - process-scoped keyboard additionally requires that the target is the
///   only eligible same-pid keyboard destination, because the transport
///   addresses a process, not a window.
pub fn decide_background_input(
    target: ExactWindowTarget,
    facts: &BackgroundTargetFacts,
    action: BackgroundAction,
) -> BackgroundInputDecision {
    match &facts.window_server {
        WindowServerOwnership::NotFound => {
            return refuse(
                refusal_codes::WINDOW_NOT_FOUND,
                format!(
                    "WindowServer has no record of window {} (closed or stale); \
                     re-enumerate windows and re-target",
                    target.window_id
                ),
                None,
            );
        }
        WindowServerOwnership::ForeignPid { owner_pid } => {
            return refuse(
                refusal_codes::OWNER_PID_MISMATCH,
                format!(
                    "window {} is owned by pid {owner_pid}, not requested pid {}; \
                     re-target the actual owner",
                    target.window_id, target.pid
                ),
                None,
            );
        }
        WindowServerOwnership::SamePid => {}
    }

    // A locked session hides every app's AX windows, so the AX checks below
    // would misreport it as an off-Space window and advise foreground input,
    // which would land on the lock screen. Report the real cause first.
    if facts.screen_locked {
        return refuse(
            refusal_codes::SCREEN_LOCKED,
            format!(
                "window {} cannot receive input: {SCREEN_LOCKED_HINT}",
                target.window_id
            ),
            None,
        );
    }

    // A blocked application answers no accessibility request, so the element
    // and window checks below would fail on missing facts and point the
    // caller at the wrong fix (re-snapshot, or go foreground). Foreground
    // delivery cannot reach it either, so there is no route to advise.
    if facts.app_unresponsive {
        return refuse(
            refusal_codes::APP_UNRESPONSIVE,
            format!(
                "pid {} is not answering accessibility requests: its main thread is busy \
                 or blocked, so no input can reach window {} until it recovers. Wait and \
                 retry; if it stays frozen, the app itself needs attention",
                target.pid, target.window_id
            ),
            None,
        );
    }

    // Accessibility refusal (kAXErrorAPIDisabled) is a TCC permission boundary,
    // not an off-Space or unresolved window. Advising foreground input would
    // fail or silently drop events, so name the cause and advise no input route.
    if let Some(scope) = facts.accessibility_denied {
        return BackgroundInputDecision::Refuse(accessibility_denied_refusal(
            target.pid,
            Some(target.window_id),
            scope,
        ));
    }

    match facts.element {
        ElementAncestry::NotAddressed | ElementAncestry::ProvenDescendant => {}
        ElementAncestry::ProvenSemanticOnly if action == BackgroundAction::AxSemantic => {}
        ElementAncestry::ProvenSemanticOnly => {
            return refuse(
                refusal_codes::ELEMENT_OUTSIDE_TARGET_WINDOW,
                format!(
                    "the addressed element is listed by window {} but draws in a window \
                     of its own (a pop-up menu), so pointer and key input routed to window \
                     {} cannot reach it; act on it by element (click or set_value with its \
                     element_token)",
                    target.window_id, target.window_id
                ),
                Some("accessibility"),
            );
        }
        ElementAncestry::OutsideTargetWindow | ElementAncestry::Unproven => {
            return refuse(
                refusal_codes::ELEMENT_OUTSIDE_TARGET_WINDOW,
                format!(
                    "the addressed element could not be proven to belong to window {}; \
                     take a fresh get_window_state snapshot and re-address it",
                    target.window_id
                ),
                Some("get_window_state"),
            );
        }
    }

    if !facts.ax_window_present {
        return refuse(
            refusal_codes::OFF_SPACE_OR_AX_UNRESOLVED,
            format!(
                "window {} is not among the process's current AXWindows (another Space, \
                 or its AX surface is unresolved); background input is refused so a \
                 sibling window cannot receive it. Observation (capture/list_windows) \
                 remains available",
                target.window_id
            ),
            Some("foreground"),
        );
    }

    // Pointer/keyboard require PROVEN not-minimized and not-hidden: an
    // unreadable attribute (`None`) is an unknown fact and unknown facts
    // never unlock a route. Semantic AX stays available either way.
    let visibility_disproven =
        !(facts.target_minimized == Some(false) && facts.app_hidden == Some(false));
    match action {
        BackgroundAction::AxSemantic => BackgroundInputDecision::Execute {
            verification: TargetBoundVerification {
                window_id: target.window_id,
            },
        },
        BackgroundAction::WindowPointer => {
            if visibility_disproven {
                return refuse(
                    refusal_codes::MINIMIZED_OR_HIDDEN,
                    format!(
                        "window {} is minimized or its application is hidden (or that \
                         state could not be proven); the routed pointer is refused in \
                         v1. Use an exact element action (click/set_value by element) \
                         instead",
                        target.window_id
                    ),
                    Some("accessibility"),
                );
            }
            BackgroundInputDecision::Execute {
                verification: TargetBoundVerification {
                    window_id: target.window_id,
                },
            }
        }
        BackgroundAction::InsertText
        | BackgroundAction::GenericKey
        | BackgroundAction::ExactWindowKeys => {
            if visibility_disproven {
                return refuse(
                    refusal_codes::MINIMIZED_OR_HIDDEN,
                    format!(
                        "window {} is minimized or its application is hidden (or that \
                         state could not be proven); raw key input is refused in v1. \
                         Use an exact element action (set_value, click \
                         action:\"confirm\"/\"press\") instead",
                        target.window_id
                    ),
                    Some("accessibility"),
                );
            }
            debug_assert!(action.is_pid_keyboard());
            if facts.competing_keyboard_destinations > 0
                && action != BackgroundAction::ExactWindowKeys
            {
                return refuse(
                    refusal_codes::SAME_PID_KEYBOARD_AMBIGUITY,
                    format!(
                        "pid {} owns {} other eligible top-level window(s); process-scoped \
                         key events cannot be proven to reach window {} and could mutate a \
                         sibling window. Use an exact element action, browser_cdp for \
                         browser content, or delivery_mode:\"foreground\"",
                        target.pid, facts.competing_keyboard_destinations, target.window_id
                    ),
                    Some("accessibility"),
                );
            }
            BackgroundInputDecision::Execute {
                verification: TargetBoundVerification {
                    window_id: target.window_id,
                },
            }
        }
    }
}

/// Decide one background action for a caller that opted in to keyboard input
/// under a lock (`locked_input`). While the session is locked, pid-routed keys
/// to a window WindowServer attributes to the pid execute when that window is
/// on screen, no other on-screen window of the pid could hold the keys, and no
/// element is addressed, and macOS did not deny accessibility for the app.
/// The lock hides the window from accessibility and no
/// window can be made key, so the keys reach the app's key window as it was
/// before the lock. Every other action, and any unlocked state, decides as
/// [`decide_background_input`].
pub fn decide_background_input_under_lock(
    target: ExactWindowTarget,
    facts: &BackgroundTargetFacts,
    action: BackgroundAction,
) -> BackgroundInputDecision {
    if !(facts.screen_locked
        && action.is_pid_keyboard()
        && facts.window_server == WindowServerOwnership::SamePid)
    {
        return decide_background_input(target, facts, action);
    }
    if let Some(scope) = facts.accessibility_denied {
        return BackgroundInputDecision::Refuse(accessibility_denied_refusal(
            target.pid,
            Some(target.window_id),
            scope,
        ));
    }
    if facts.element != ElementAncestry::NotAddressed {
        return refuse(
            refusal_codes::SCREEN_LOCKED,
            format!(
                "locked_input cannot address an element: the lock hides window {} from \
                 accessibility, so the element cannot be proven or focused. Address the \
                 window alone, or unlock the Mac",
                target.window_id
            ),
            None,
        );
    }
    match facts.locked_on_screen_siblings {
        Some(0) => BackgroundInputDecision::Execute {
            verification: TargetBoundVerification {
                window_id: target.window_id,
            },
        },
        Some(siblings) => refuse(
            refusal_codes::SAME_PID_KEYBOARD_AMBIGUITY,
            format!(
                "pid {} has {siblings} other on-screen window(s); under the lock no window \
                 can be made key, so locked_input keys could reach one of them instead of \
                 window {}. Close the other windows, or unlock the Mac",
                target.pid, target.window_id
            ),
            None,
        ),
        None => refuse(
            refusal_codes::SCREEN_LOCKED,
            format!(
                "WindowServer does not list window {} on screen (minimized, hidden or on \
                 another Space), so locked_input keys would reach another window. Unlock \
                 the Mac",
                target.window_id
            ),
            None,
        ),
    }
}

/// The exact-window resolution string reported by the read-only capability
/// section.
fn exact_window_status(facts: &BackgroundTargetFacts) -> &'static str {
    match &facts.window_server {
        WindowServerOwnership::NotFound => "not_found",
        WindowServerOwnership::ForeignPid { .. } => "owner_mismatch",
        WindowServerOwnership::SamePid if facts.screen_locked => "screen_locked",
        WindowServerOwnership::SamePid if facts.app_unresponsive => "app_unresponsive",
        WindowServerOwnership::SamePid if facts.accessibility_denied.is_some() => {
            "accessibility_denied"
        }
        WindowServerOwnership::SamePid if facts.ax_window_present => "matched",
        WindowServerOwnership::SamePid => "ax_unresolved",
    }
}

/// Build the additive read-only `background_input` capability report from the
/// same pure facts that gate every action.
///
/// Semantics: `available` means the route's prerequisites are currently
/// proven, not that a future call is guaranteed to succeed; every action
/// revalidates instead of trusting this report. The report contains no window
/// titles, control values, or private symbol addresses.
///
/// `keyboard_action` is the class the platform's window-addressed keyboard
/// tools are gated as (`ExactWindowKeys` where the key-window transport
/// exists, else `GenericKey`), so the `pid_keyboard` route reports what those
/// tools would decide rather than a stricter class they never use.
pub fn background_input_capability_report(
    target: ExactWindowTarget,
    facts: &BackgroundTargetFacts,
    keyboard_action: BackgroundAction,
    one_shot_capture_available: Option<bool>,
) -> Value {
    debug_assert!(keyboard_action.is_pid_keyboard());
    let route_entry = |route: &str, action: BackgroundAction| -> Value {
        match decide_background_input(target, facts, action) {
            BackgroundInputDecision::Execute { .. } => {
                json!({ "route": route, "status": "available" })
            }
            BackgroundInputDecision::Refuse(refusal) => {
                json!({ "route": route, "status": "refused", "reason": refusal.code })
            }
        }
    };
    json!({
        "exact_window": {
            "status": exact_window_status(facts),
            "pid": target.pid,
            "window_id": target.window_id,
        },
        "routes": [
            route_entry("accessibility", BackgroundAction::AxSemantic),
            route_entry("window_pointer", BackgroundAction::WindowPointer),
            route_entry("pid_keyboard", keyboard_action),
        ],
        "observation": {
            "one_shot_capture": match one_shot_capture_available {
                Some(true) => "available",
                Some(false) => "unavailable",
                None => "unknown",
            },
            "frame_freshness": "unknown",
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: ExactWindowTarget = ExactWindowTarget {
        pid: 42,
        window_id: 700,
    };

    fn matched_facts() -> BackgroundTargetFacts {
        BackgroundTargetFacts {
            window_server: WindowServerOwnership::SamePid,
            ax_window_present: true,
            target_minimized: Some(false),
            app_hidden: Some(false),
            competing_keyboard_destinations: 0,
            element: ElementAncestry::NotAddressed,
            screen_locked: false,
            locked_on_screen_siblings: None,
            app_unresponsive: false,
            accessibility_denied: None,
        }
    }

    const ALL_ACTIONS: [BackgroundAction; 4] = [
        BackgroundAction::AxSemantic,
        BackgroundAction::WindowPointer,
        BackgroundAction::InsertText,
        BackgroundAction::GenericKey,
    ];

    fn code_of(decision: BackgroundInputDecision) -> &'static str {
        match decision {
            BackgroundInputDecision::Refuse(refusal) => refusal.code,
            BackgroundInputDecision::Execute { .. } => panic!("expected a refusal"),
        }
    }

    /// Regression for the proven same-PID wrong-target case: target window A
    /// requested while sibling window B is the process's focused/eligible
    /// window. Process-scoped keyboard must refuse before dispatch — an
    /// explicit `window_id` is an address, not delivery proof.
    #[test]
    fn two_window_process_refuses_background_keyboard_for_both_text_and_keys() {
        let facts = BackgroundTargetFacts {
            competing_keyboard_destinations: 1,
            ..matched_facts()
        };
        for action in [BackgroundAction::InsertText, BackgroundAction::GenericKey] {
            assert_eq!(
                code_of(decide_background_input(TARGET, &facts, action)),
                refusal_codes::SAME_PID_KEYBOARD_AMBIGUITY,
                "{action:?} must refuse while a sibling keyboard destination exists"
            );
        }
        // Semantic AX and the stamped window-local pointer remain available:
        // they are window-addressed, not process-addressed.
        for action in [
            BackgroundAction::AxSemantic,
            BackgroundAction::WindowPointer,
        ] {
            assert!(
                decide_background_input(TARGET, &facts, action).is_execute(),
                "{action:?} is window-addressed and stays available"
            );
        }
    }

    #[test]
    fn stale_window_id_refuses_every_mutation() {
        let facts = BackgroundTargetFacts {
            window_server: WindowServerOwnership::NotFound,
            ax_window_present: false,
            ..matched_facts()
        };
        for action in ALL_ACTIONS {
            assert_eq!(
                code_of(decide_background_input(TARGET, &facts, action)),
                refusal_codes::WINDOW_NOT_FOUND,
                "{action:?}"
            );
        }
    }

    #[test]
    fn foreign_owner_refuses_every_mutation() {
        let facts = BackgroundTargetFacts {
            window_server: WindowServerOwnership::ForeignPid { owner_pid: 900 },
            ..matched_facts()
        };
        for action in ALL_ACTIONS {
            assert_eq!(
                code_of(decide_background_input(TARGET, &facts, action)),
                refusal_codes::OWNER_PID_MISMATCH,
                "{action:?}"
            );
        }
    }

    /// Off-Space / AX-unresolved targets are observation-only: no route may
    /// send input, and no sibling window may be used instead.
    #[test]
    fn ax_unresolved_target_is_observation_only() {
        let facts = BackgroundTargetFacts {
            ax_window_present: false,
            ..matched_facts()
        };
        for action in ALL_ACTIONS {
            assert_eq!(
                code_of(decide_background_input(TARGET, &facts, action)),
                refusal_codes::OFF_SPACE_OR_AX_UNRESOLVED,
                "{action:?}"
            );
        }
    }

    /// Minimized/hidden targets retain exact semantic AX actions; raw keys and
    /// the routed pointer refuse rather than restoring the window.
    #[test]
    fn minimized_or_hidden_keeps_semantic_ax_and_refuses_keys_and_pointer() {
        for facts in [
            BackgroundTargetFacts {
                target_minimized: Some(true),
                ..matched_facts()
            },
            BackgroundTargetFacts {
                app_hidden: Some(true),
                ..matched_facts()
            },
        ] {
            assert!(
                decide_background_input(TARGET, &facts, BackgroundAction::AxSemantic).is_execute()
            );
            for action in [
                BackgroundAction::WindowPointer,
                BackgroundAction::InsertText,
                BackgroundAction::GenericKey,
            ] {
                assert_eq!(
                    code_of(decide_background_input(TARGET, &facts, action)),
                    refusal_codes::MINIMIZED_OR_HIDDEN,
                    "{action:?}"
                );
            }
        }
    }

    /// Unknown visibility fails closed: when minimized/hidden state could not
    /// be read, the routed pointer and raw keys refuse exactly as if the
    /// window were minimized, while exact semantic AX actions remain allowed.
    #[test]
    fn unknown_visibility_fails_closed_for_pointer_and_keyboard() {
        for facts in [
            BackgroundTargetFacts {
                target_minimized: None,
                ..matched_facts()
            },
            BackgroundTargetFacts {
                app_hidden: None,
                ..matched_facts()
            },
        ] {
            assert!(
                decide_background_input(TARGET, &facts, BackgroundAction::AxSemantic).is_execute()
            );
            for action in [
                BackgroundAction::WindowPointer,
                BackgroundAction::InsertText,
                BackgroundAction::GenericKey,
            ] {
                assert_eq!(
                    code_of(decide_background_input(TARGET, &facts, action)),
                    refusal_codes::MINIMIZED_OR_HIDDEN,
                    "{action:?}"
                );
            }
        }
    }

    /// CUA-1767: a second window of the same process (LibreOffice's Find &
    /// Replace beside the sheet) is not an ambiguity when the transport makes
    /// the exact window key first. Every other guard still applies.
    #[test]
    fn exact_window_keys_ignore_sibling_windows_but_keep_other_guards() {
        let facts = BackgroundTargetFacts {
            competing_keyboard_destinations: 2,
            ..matched_facts()
        };
        assert!(
            decide_background_input(TARGET, &facts, BackgroundAction::ExactWindowKeys).is_execute()
        );
        for broken in [
            BackgroundTargetFacts {
                target_minimized: Some(true),
                ..facts.clone()
            },
            BackgroundTargetFacts {
                app_hidden: None,
                ..facts.clone()
            },
            BackgroundTargetFacts {
                ax_window_present: false,
                ..facts.clone()
            },
            BackgroundTargetFacts {
                element: ElementAncestry::OutsideTargetWindow,
                ..facts.clone()
            },
        ] {
            assert!(
                !decide_background_input(TARGET, &broken, BackgroundAction::ExactWindowKeys)
                    .is_execute()
            );
        }
    }

    /// The singleton rule: with no competing keyboard destination, exact
    /// background text/keys are permitted and verification is target-bound.
    #[test]
    fn singleton_window_permits_background_keyboard_with_target_bound_verification() {
        let facts = matched_facts();
        for action in [BackgroundAction::InsertText, BackgroundAction::GenericKey] {
            match decide_background_input(TARGET, &facts, action) {
                BackgroundInputDecision::Execute { verification } => {
                    assert_eq!(verification.window_id, TARGET.window_id);
                }
                other => panic!("{action:?} expected Execute, got {other:?}"),
            }
        }
    }

    /// An addressed element that cannot be proven to descend from the
    /// requested window refuses every route — a cached element under the right
    /// cache key is not sufficient after a lifecycle or Space transition.
    #[test]
    fn unproven_element_ancestry_refuses_all_routes() {
        for element in [
            ElementAncestry::OutsideTargetWindow,
            ElementAncestry::Unproven,
        ] {
            let facts = BackgroundTargetFacts {
                element,
                ..matched_facts()
            };
            for action in ALL_ACTIONS {
                assert_eq!(
                    code_of(decide_background_input(TARGET, &facts, action)),
                    refusal_codes::ELEMENT_OUTSIDE_TARGET_WINDOW,
                    "{action:?} with {element:?}"
                );
            }
        }
    }

    #[test]
    fn proven_element_ancestry_executes_semantic_ax_even_when_minimized() {
        let facts = BackgroundTargetFacts {
            element: ElementAncestry::ProvenDescendant,
            target_minimized: Some(true),
            ..matched_facts()
        };
        assert!(decide_background_input(TARGET, &facts, BackgroundAction::AxSemantic).is_execute());
    }

    /// A Catalyst pop-up menu item is listed by the window but draws in its
    /// own: a semantic AX action reaches it, routed pointer and keys do not.
    #[test]
    fn semantic_only_element_admits_only_semantic_ax() {
        let facts = BackgroundTargetFacts {
            element: ElementAncestry::ProvenSemanticOnly,
            ..matched_facts()
        };
        assert!(decide_background_input(TARGET, &facts, BackgroundAction::AxSemantic).is_execute());
        for action in [
            BackgroundAction::WindowPointer,
            BackgroundAction::InsertText,
            BackgroundAction::GenericKey,
            BackgroundAction::ExactWindowKeys,
        ] {
            match decide_background_input(TARGET, &facts, action) {
                BackgroundInputDecision::Refuse(refusal) => {
                    assert_eq!(refusal.code, refusal_codes::ELEMENT_OUTSIDE_TARGET_WINDOW);
                    assert_eq!(refusal.advice, Some("accessibility"), "{action:?}");
                }
                other => panic!("{action:?} expected a refusal, got {other:?}"),
            }
        }
        let off_space = BackgroundTargetFacts {
            ax_window_present: false,
            ..facts
        };
        assert_eq!(
            code_of(decide_background_input(
                TARGET,
                &off_space,
                BackgroundAction::AxSemantic
            )),
            refusal_codes::OFF_SPACE_OR_AX_UNRESOLVED
        );
    }

    /// Refusal precedence: exactness failures are reported before state or
    /// cardinality failures so the caller fixes the most fundamental fact.
    #[test]
    fn refusal_precedence_owner_before_element_before_scope_before_state() {
        let worst = BackgroundTargetFacts {
            window_server: WindowServerOwnership::ForeignPid { owner_pid: 9 },
            ax_window_present: false,
            target_minimized: Some(true),
            app_hidden: Some(true),
            competing_keyboard_destinations: 3,
            element: ElementAncestry::OutsideTargetWindow,
            screen_locked: false,
            locked_on_screen_siblings: None,
            app_unresponsive: false,
            accessibility_denied: None,
        };
        assert_eq!(
            code_of(decide_background_input(
                TARGET,
                &worst,
                BackgroundAction::InsertText
            )),
            refusal_codes::OWNER_PID_MISMATCH
        );
        let bad_element = BackgroundTargetFacts {
            window_server: WindowServerOwnership::SamePid,
            ..worst.clone()
        };
        assert_eq!(
            code_of(decide_background_input(
                TARGET,
                &bad_element,
                BackgroundAction::InsertText
            )),
            refusal_codes::ELEMENT_OUTSIDE_TARGET_WINDOW
        );
        let unresolved = BackgroundTargetFacts {
            element: ElementAncestry::NotAddressed,
            ..bad_element
        };
        assert_eq!(
            code_of(decide_background_input(
                TARGET,
                &unresolved,
                BackgroundAction::InsertText
            )),
            refusal_codes::OFF_SPACE_OR_AX_UNRESOLVED
        );
        let minimized = BackgroundTargetFacts {
            ax_window_present: true,
            ..unresolved
        };
        assert_eq!(
            code_of(decide_background_input(
                TARGET,
                &minimized,
                BackgroundAction::InsertText
            )),
            refusal_codes::MINIMIZED_OR_HIDDEN
        );
    }

    #[test]
    fn capability_report_shape_is_stable() {
        let report = background_input_capability_report(
            TARGET,
            &matched_facts(),
            BackgroundAction::GenericKey,
            Some(true),
        );
        assert_eq!(report["exact_window"]["status"], "matched");
        assert_eq!(report["exact_window"]["pid"], 42);
        assert_eq!(report["exact_window"]["window_id"], 700);
        assert_eq!(report["routes"][0]["route"], "accessibility");
        assert_eq!(report["routes"][0]["status"], "available");
        assert_eq!(report["routes"][2]["route"], "pid_keyboard");
        assert_eq!(report["routes"][2]["status"], "available");
        assert_eq!(report["observation"]["one_shot_capture"], "available");
        assert_eq!(report["observation"]["frame_freshness"], "unknown");
    }

    #[test]
    fn capability_report_refusals_carry_stable_reason_codes() {
        let facts = BackgroundTargetFacts {
            ax_window_present: false,
            ..matched_facts()
        };
        let report = background_input_capability_report(
            TARGET,
            &facts,
            BackgroundAction::GenericKey,
            Some(false),
        );
        assert_eq!(report["exact_window"]["status"], "ax_unresolved");
        for route in report["routes"].as_array().unwrap() {
            assert_eq!(route["status"], "refused");
            assert_eq!(route["reason"], refusal_codes::OFF_SPACE_OR_AX_UNRESOLVED);
        }
        assert_eq!(report["observation"]["one_shot_capture"], "unavailable");

        let two_windows = BackgroundTargetFacts {
            competing_keyboard_destinations: 1,
            ..matched_facts()
        };
        let report = background_input_capability_report(
            TARGET,
            &two_windows,
            BackgroundAction::GenericKey,
            None,
        );
        assert_eq!(report["routes"][0]["status"], "available");
        assert_eq!(report["routes"][2]["status"], "refused");
        assert_eq!(
            report["routes"][2]["reason"],
            refusal_codes::SAME_PID_KEYBOARD_AMBIGUITY
        );
        assert_eq!(report["observation"]["one_shot_capture"], "unknown");
    }

    /// #4241: Chrome with one browser window and its omnibox popup open. The
    /// popup is a second same-pid destination, so the generic class refuses,
    /// but window-addressed keyboard tools are gated as `ExactWindowKeys`
    /// where that transport exists. The report must say what those tools
    /// will do, not send the agent to foreground for nothing.
    #[test]
    fn capability_report_judges_pid_keyboard_as_the_tools_gate_it() {
        let popup_open = BackgroundTargetFacts {
            competing_keyboard_destinations: 1,
            ..matched_facts()
        };
        let exact = background_input_capability_report(
            TARGET,
            &popup_open,
            BackgroundAction::ExactWindowKeys,
            Some(true),
        );
        assert_eq!(exact["routes"][2]["route"], "pid_keyboard");
        assert_eq!(exact["routes"][2]["status"], "available");

        let generic = background_input_capability_report(
            TARGET,
            &popup_open,
            BackgroundAction::GenericKey,
            Some(true),
        );
        assert_eq!(generic["routes"][2]["status"], "refused");
        assert_eq!(
            generic["routes"][2]["reason"],
            refusal_codes::SAME_PID_KEYBOARD_AMBIGUITY
        );

        // The exact-window class still reports every other guard.
        let minimized = BackgroundTargetFacts {
            target_minimized: Some(true),
            ..popup_open
        };
        let report = background_input_capability_report(
            TARGET,
            &minimized,
            BackgroundAction::ExactWindowKeys,
            Some(true),
        );
        assert_eq!(report["routes"][2]["status"], "refused");
        assert_eq!(
            report["routes"][2]["reason"],
            refusal_codes::MINIMIZED_OR_HIDDEN
        );
    }

    /// A locked session (screen saver or display sleep) empties every app's
    /// AXWindows. Every route refuses with `screen_locked`, not the misleading
    /// off-Space code, and no refusal advises foreground input, which would
    /// reach the lock screen.
    #[test]
    fn locked_screen_refuses_every_route_without_foreground_advice() {
        let facts = BackgroundTargetFacts {
            screen_locked: true,
            ax_window_present: false,
            element: ElementAncestry::Unproven,
            ..matched_facts()
        };
        for action in ALL_ACTIONS {
            match decide_background_input(TARGET, &facts, action) {
                BackgroundInputDecision::Refuse(refusal) => {
                    assert_eq!(refusal.code, refusal_codes::SCREEN_LOCKED, "{action:?}");
                    assert_eq!(refusal.advice, None, "{action:?}");
                    assert!(refusal.reason.contains("display sleeps"));
                }
                BackgroundInputDecision::Execute { .. } => panic!("{action:?} must refuse"),
            }
        }
        let report = background_input_capability_report(
            TARGET,
            &facts,
            BackgroundAction::GenericKey,
            Some(true),
        );
        assert_eq!(report["exact_window"]["status"], "screen_locked");
        for route in report["routes"].as_array().unwrap() {
            assert_eq!(route["reason"], refusal_codes::SCREEN_LOCKED);
        }
    }

    /// A stale or foreign window id is still reported as such while locked:
    /// re-targeting is needed either way.
    #[test]
    fn ownership_failures_precede_the_lock() {
        let facts = BackgroundTargetFacts {
            window_server: WindowServerOwnership::NotFound,
            screen_locked: true,
            ..matched_facts()
        };
        assert_eq!(
            code_of(decide_background_input(
                TARGET,
                &facts,
                BackgroundAction::AxSemantic
            )),
            refusal_codes::WINDOW_NOT_FOUND
        );
    }

    /// #9253: a frozen app made every AX fact read as missing, so a click by
    /// element was refused as `element_outside_target_window` and a click by
    /// pixel as `off_space_or_ax_unresolved` (advising foreground, which also
    /// failed). The refusal now names the cause and advises no route.
    #[test]
    fn an_unresponsive_app_is_refused_as_unresponsive_before_element_or_scope() {
        let frozen = BackgroundTargetFacts {
            ax_window_present: false,
            target_minimized: None,
            app_hidden: None,
            element: ElementAncestry::Unproven,
            app_unresponsive: true,
            ..matched_facts()
        };
        for action in [
            BackgroundAction::AxSemantic,
            BackgroundAction::WindowPointer,
            BackgroundAction::InsertText,
            BackgroundAction::GenericKey,
            BackgroundAction::ExactWindowKeys,
        ] {
            let decision = decide_background_input(TARGET, &frozen, action);
            let BackgroundInputDecision::Refuse(refusal) = decision else {
                panic!("{action:?} must be refused, got {decision:?}");
            };
            assert_eq!(refusal.code, refusal_codes::APP_UNRESPONSIVE, "{action:?}");
            assert_eq!(refusal.advice, None, "no route reaches a frozen app");
            assert!(refusal
                .reason
                .contains("not answering accessibility requests"));
        }
        // With no element addressed it still outranks the off-Space refusal.
        let unaddressed = BackgroundTargetFacts {
            element: ElementAncestry::NotAddressed,
            ..frozen.clone()
        };
        assert_eq!(
            code_of(decide_background_input(
                TARGET,
                &unaddressed,
                BackgroundAction::WindowPointer
            )),
            refusal_codes::APP_UNRESPONSIVE
        );
        // Stale/foreign windows and a locked screen are still named first.
        let gone = BackgroundTargetFacts {
            window_server: WindowServerOwnership::NotFound,
            ..frozen.clone()
        };
        assert_eq!(
            code_of(decide_background_input(
                TARGET,
                &gone,
                BackgroundAction::AxSemantic
            )),
            refusal_codes::WINDOW_NOT_FOUND
        );
        let locked = BackgroundTargetFacts {
            screen_locked: true,
            ..frozen.clone()
        };
        assert_eq!(
            code_of(decide_background_input(
                TARGET,
                &locked,
                BackgroundAction::AxSemantic
            )),
            refusal_codes::SCREEN_LOCKED
        );
        let report = background_input_capability_report(
            TARGET,
            &frozen,
            BackgroundAction::GenericKey,
            Some(true),
        );
        assert_eq!(report["exact_window"]["status"], "app_unresponsive");
        for route in report["routes"].as_array().unwrap() {
            assert_eq!(route["reason"], "app_unresponsive", "{route}");
        }
    }

    #[test]
    fn accessibility_denied_refuses_every_route_without_foreground_advice() {
        let cases = [
            (
                AccessibilityDeniedScope::PerApp,
                "not selected or set to Ask First",
            ),
            (
                AccessibilityDeniedScope::None,
                "Accessibility is not granted for this process",
            ),
            (
                AccessibilityDeniedScope::AllApps,
                "appears granted for all applications",
            ),
        ];
        for (scope, expected_phrase) in cases {
            let denied = BackgroundTargetFacts {
                ax_window_present: false,
                target_minimized: None,
                app_hidden: None,
                element: ElementAncestry::Unproven,
                accessibility_denied: Some(scope),
                ..matched_facts()
            };
            for action in [
                BackgroundAction::AxSemantic,
                BackgroundAction::WindowPointer,
                BackgroundAction::InsertText,
                BackgroundAction::GenericKey,
                BackgroundAction::ExactWindowKeys,
            ] {
                let decision = decide_background_input(TARGET, &denied, action);
                let BackgroundInputDecision::Refuse(refusal) = decision else {
                    panic!("{scope:?} {action:?} must be refused, got {decision:?}");
                };
                assert_eq!(
                    refusal.code,
                    refusal_codes::ACCESSIBILITY_DENIED,
                    "{scope:?} {action:?}"
                );
                assert_eq!(
                    refusal.advice, None,
                    "accessibility denial must never recommend foreground"
                );
                assert!(
                    refusal.reason.contains("kAXErrorAPIDisabled")
                        && refusal.reason.contains(expected_phrase),
                    "unexpected reason for {scope:?}: {}",
                    refusal.reason
                );
            }
            let unaddressed = BackgroundTargetFacts {
                element: ElementAncestry::NotAddressed,
                ..denied.clone()
            };
            assert_eq!(
                code_of(decide_background_input(
                    TARGET,
                    &unaddressed,
                    BackgroundAction::WindowPointer
                )),
                refusal_codes::ACCESSIBILITY_DENIED
            );
            let report = background_input_capability_report(
                TARGET,
                &denied,
                BackgroundAction::ExactWindowKeys,
                Some(true),
            );
            assert_eq!(report["exact_window"]["status"], "accessibility_denied");
            for route in report["routes"].as_array().unwrap() {
                assert_eq!(route["status"], "refused", "{route}");
                assert_eq!(route["reason"], "accessibility_denied", "{route}");
            }
        }

        // Higher-precedence facts still win over accessibility_denied.
        let denied = BackgroundTargetFacts {
            ax_window_present: false,
            accessibility_denied: Some(AccessibilityDeniedScope::PerApp),
            ..matched_facts()
        };
        assert_eq!(
            code_of(decide_background_input(
                TARGET,
                &BackgroundTargetFacts {
                    window_server: WindowServerOwnership::NotFound,
                    ..denied.clone()
                },
                BackgroundAction::WindowPointer
            )),
            refusal_codes::WINDOW_NOT_FOUND
        );
        assert_eq!(
            code_of(decide_background_input(
                TARGET,
                &BackgroundTargetFacts {
                    screen_locked: true,
                    ..denied.clone()
                },
                BackgroundAction::WindowPointer
            )),
            refusal_codes::SCREEN_LOCKED
        );
        assert_eq!(
            code_of(decide_background_input(
                TARGET,
                &BackgroundTargetFacts {
                    app_unresponsive: true,
                    ..denied
                },
                BackgroundAction::WindowPointer
            )),
            refusal_codes::APP_UNRESPONSIVE
        );
    }

    #[test]
    fn locked_input_lets_only_pid_keys_to_a_sole_on_screen_window_through_a_lock() {
        let locked = BackgroundTargetFacts {
            screen_locked: true,
            ax_window_present: false,
            target_minimized: None,
            app_hidden: None,
            locked_on_screen_siblings: Some(0),
            ..matched_facts()
        };
        for action in [
            BackgroundAction::InsertText,
            BackgroundAction::GenericKey,
            BackgroundAction::ExactWindowKeys,
        ] {
            assert!(
                decide_background_input_under_lock(TARGET, &locked, action).is_execute(),
                "{action:?}"
            );
            let denied = BackgroundTargetFacts {
                accessibility_denied: Some(AccessibilityDeniedScope::PerApp),
                ..locked.clone()
            };
            assert_eq!(
                code_of(decide_background_input_under_lock(TARGET, &denied, action)),
                refusal_codes::ACCESSIBILITY_DENIED,
                "{action:?}"
            );
            let sibling = BackgroundTargetFacts {
                locked_on_screen_siblings: Some(1),
                ..locked.clone()
            };
            assert_eq!(
                code_of(decide_background_input_under_lock(TARGET, &sibling, action)),
                refusal_codes::SAME_PID_KEYBOARD_AMBIGUITY,
                "{action:?}"
            );
            let off_screen = BackgroundTargetFacts {
                locked_on_screen_siblings: None,
                ..locked.clone()
            };
            assert_eq!(
                code_of(decide_background_input_under_lock(
                    TARGET,
                    &off_screen,
                    action
                )),
                refusal_codes::SCREEN_LOCKED,
                "{action:?}"
            );
            let element = BackgroundTargetFacts {
                element: ElementAncestry::Unproven,
                ..locked.clone()
            };
            assert_eq!(
                code_of(decide_background_input_under_lock(TARGET, &element, action)),
                refusal_codes::SCREEN_LOCKED,
                "{action:?}"
            );
        }
        for action in [
            BackgroundAction::AxSemantic,
            BackgroundAction::WindowPointer,
        ] {
            assert_eq!(
                code_of(decide_background_input_under_lock(TARGET, &locked, action)),
                refusal_codes::SCREEN_LOCKED,
                "{action:?}"
            );
        }
        let foreign = BackgroundTargetFacts {
            window_server: WindowServerOwnership::ForeignPid { owner_pid: 9 },
            ..locked
        };
        assert_eq!(
            code_of(decide_background_input_under_lock(
                TARGET,
                &foreign,
                BackgroundAction::InsertText
            )),
            refusal_codes::OWNER_PID_MISMATCH
        );
        let unlocked_two_windows = BackgroundTargetFacts {
            competing_keyboard_destinations: 1,
            ..matched_facts()
        };
        assert_eq!(
            code_of(decide_background_input_under_lock(
                TARGET,
                &unlocked_two_windows,
                BackgroundAction::InsertText
            )),
            refusal_codes::SAME_PID_KEYBOARD_AMBIGUITY
        );
    }
}

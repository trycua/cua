// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background actions never open a menu in a window another app covers: WindowServer raises the
//! menu's window group, and the user sees that for a frame or two before the guard undoes it.
//! `set_value` types a popup's title instead. A SwiftUI `Menu` has no other route, so its press
//! waits until the user is idle and otherwise returns `user_busy`.

use cua_driver_core::os::Refusal;
use cua_driver_core::user_activity;

use crate::ax::bindings::{copy_action_names, copy_string_attr, AXUIElementRef};
use crate::key_focus_guard::menu_would_raise;
use crate::os::text;

/// The element's title, or its accessibility label when it has no title (an
/// AppKit control labelled by `setAccessibilityLabel`).
pub(crate) fn label(element: AXUIElementRef) -> String {
    let title = unsafe { copy_string_attr(element, "AXTitle") }.unwrap_or_default();
    if !title.is_empty() {
        return title;
    }
    unsafe { copy_string_attr(element, "AXDescription") }.unwrap_or_default()
}

/// The refusal for `doing` something that would open a menu in `window_id` while
/// another app's window covers it.
fn refusal((pid, window_id): (i32, u32), reason: &'static str, doing: &str) -> Refusal {
    Refusal::background(format!(
        "{doing} opens a menu, which raises window {window_id} over the one in front"
    ))
    .reason(reason)
    .target(pid as u32, u64::from(window_id))
}

/// [`refusal`] for the menu of a popup button that reads `current`.
pub(crate) fn popup_refusal(target: (i32, u32), doing: &str, current: &str) -> Refusal {
    let doing = format!("{doing}, which reads \"{current}\",");
    refusal(target, "popup_menu_would_raise_window", &doing)
}

/// A press on a menu button of a covered window waits, blocking and bounded, until the user is
/// idle. `Some`: they stayed busy, and nothing is sent. `waited` is set, and `windows` cleared,
/// when it blocked.
fn defer_menu_button(
    pid: i32,
    window_id: u32,
    element_index: Option<usize>,
    element: AXUIElementRef,
    windows: &mut crate::windows::OnScreenWindows,
    waited: &mut bool,
) -> Option<Refusal> {
    if crate::input::ax_actions::popup_menu_is_open(element)
        || !menu_would_raise(pid, window_id, Some(&mut *windows))
    {
        return None;
    }
    // Waiting for user idle can span seconds.
    *waited = true;
    windows.clear();
    let policy = user_activity::Policy::DEFAULT;
    match user_activity::wait_until_idle(&policy, crate::hid_activity::user_activity) {
        user_activity::Outcome::Idle { .. } => None,
        user_activity::Outcome::Busy { waited } => Some(user_activity::busy_refusal(
            &format!(
                "pressing {}",
                describe(element_index, "AXMenuButton", &label(element))
            ),
            waited,
            &policy,
        )),
    }
}

/// `[3] AXButton "Copy"`, or `the AXButton "Copy" at that point` without an
/// index.
pub(crate) fn describe(element_index: Option<usize>, role: &str, label: &str) -> String {
    match element_index {
        Some(index) => format!("[{index}] {role} \"{label}\""),
        None => format!("the {role} \"{label}\" at that point"),
    }
}

/// Refusal for a background press or right-click (`context`) that would open a popup's or a context
/// menu and raise its window. A menu button is deferred instead.
pub(crate) fn background_menu_refusal(
    (pid, window_id): (i32, u32),
    element_index: Option<usize>,
    element: AXUIElementRef,
    role: &str,
    context: bool,
    windows: &mut crate::windows::OnScreenWindows,
    waited: &mut bool,
) -> Option<Refusal> {
    if role == "AXMenuButton" {
        return defer_menu_button(pid, window_id, element_index, element, windows, waited);
    }
    if role == "AXPopUpButton" {
        let refusal = crate::os::popup::background_popup_open_refusal(
            pid,
            window_id,
            element_index,
            element,
            windows,
        );
        if refusal.is_some() {
            return refusal;
        }
    }
    // A web page's elements all advertise AXShowMenu, and nothing says a menu opens.
    if !context
        || matches!(
            text::classify_target_web_area(pid, Some(element as usize), Some(window_id),),
            text::WebAreaClassification::WebContent
        )
        || !unsafe { copy_action_names(element) }
            .iter()
            .any(|action| action == "AXShowMenu")
        || !menu_would_raise(pid, window_id, Some(windows))
    {
        return None;
    }
    let doing = format!(
        "right-clicking {}",
        describe(element_index, role, &label(element))
    );
    let reason = "context_menu_would_raise_window";
    Some(refusal((pid, window_id), reason, &doing))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_menu_that_would_raise_its_window_is_left_to_the_foreground() {
        let popup = describe(Some(1), "AXPopUpButton", "Team");
        let doing = format!("pressing \"down\" on {popup}");
        let button = describe(None, "AXButton", "Context");
        for (refused, reason, said) in [
            (
                popup_refusal((7, 42), &doing, "Choose a team"),
                "popup_menu_would_raise_window",
                ["[1] AXPopUpButton \"Team\"", "Choose a team"],
            ),
            (
                refusal((7, 42), "context_menu_would_raise_window", &button),
                "context_menu_would_raise_window",
                ["the AXButton \"Context\" at that point", "window 42"],
            ),
        ] {
            let (text, fault) = (refused.to_string(), refused.fault().unwrap());
            assert_eq!(fault.code.as_str(), "background_unavailable");
            assert_eq!(fault.reason, Some(reason));
            assert_eq!(fault.target, (Some(7), Some(42)));
            assert!(fault.escalation.is_some());
            assert!(said.iter().all(|part| text.contains(part)), "{text}");
        }
    }
}

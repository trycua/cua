// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background actions never open a menu in a window another app covers.
//!
//! When an app that is not frontmost opens a menu (a popup button's menu, a
//! context menu), WindowServer orders the menu's window group to the front,
//! and the group includes the window the menu belongs to. The key-focus guard
//! puts the user's window back about 20 ms later, but the raise is on the
//! user's screen for a frame or two first, so a background action that would
//! open one is refused with `background_unavailable` and nothing is sent.
//! `set_value` first tries to choose a popup's item by typing its title into
//! the closed popup (type-select), which opens no menu.
//!
//! A SwiftUI `Menu` (`AXMenuButton`) has no such route: its items exist only
//! in the open menu, so refusing it would leave the agent unable to use it.
//! Pressing it opens the menu, and the raise lasts the same frame or two
//! before the key-focus guard puts the user's window back. That is allowed
//! only when it cannot interrupt the user: [`defer_menu_button`] first waits,
//! for a bounded time, until the user has stopped using the mouse and
//! keyboard (`cua_driver_core::user_activity`), and returns the retryable
//! `user_busy` result if they have not.

use cua_driver_core::os_backend::{NoBackground, RaisingMenu, Refusal};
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

/// The refusal for an action on `target` (e.g. `[3] AXPopUpButton "Team"`)
/// that would open `menu` in `window_id` while another app's window covers it.
/// `doing` names the action ("choosing \"High\"", "opening it").
pub(crate) fn refusal(
    pid: i32,
    window_id: u32,
    target: &str,
    menu: RaisingMenu,
    doing: &str,
    current: Option<&str>,
) -> Refusal {
    NoBackground::MenuWouldRaise {
        pid: pid as u32,
        window: window_id.into(),
        target: target.to_owned(),
        menu,
        doing: doing.to_owned(),
        current: current.map(str::to_owned),
    }
    .into()
}

/// A background press or show-menu on a menu button whose window another
/// app covers. Blocks (call it from a blocking thread) until the user has been
/// idle for [`user_activity::IDLE_THRESHOLD`], for at most
/// [`user_activity::WAIT_BOUND`]. `None`: go ahead (the menu raises nothing, or
/// the user is idle). `Some`: the user stayed busy, so nothing is sent and the
/// caller returns this `user_busy` result. `waited` is set, and `windows`
/// cleared, when it blocked.
fn defer_menu_button(
    pid: i32,
    window_id: u32,
    element_index: Option<usize>,
    element: AXUIElementRef,
    windows: &mut crate::windows::OnScreenWindows,
    waited: &mut bool,
) -> Option<Refusal> {
    if crate::os::popup::popup_menu_is_open(element)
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

/// Refusal for a background right-click, show-menu, or press on `element`
/// that would open a menu raising `window_id` over another app's window: the
/// menu of a popup button, or the context menu of an element that advertises
/// `AXShowMenu`. `context` is true for a right-click or show-menu. A menu button
/// is deferred instead (see [`defer_menu_button`] for `windows` and `waited`).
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
    // A web page's elements all advertise AXShowMenu, and a right-click there
    // is a DOM contextmenu event the page may or may not answer with a menu:
    // nothing says one opens, so web content keeps its delivery.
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
    Some(refusal(
        pid,
        window_id,
        &describe(element_index, role, &label(element)),
        RaisingMenu::Context,
        "right-clicking",
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::os::testing::published;

    #[test]
    fn a_refused_popup_is_background_unavailable_and_names_the_route() {
        let refused = refusal(
            7,
            42,
            &describe(Some(3), "AXPopUpButton", "Priority"),
            RaisingMenu::Choose {
                type_select: Some("app_not_active"),
            },
            "choosing \"High\"",
            Some("Low"),
        );
        let message = refused.to_string();
        assert!(
            message.contains("[3] AXPopUpButton \"Priority\""),
            "{message}"
        );
        assert!(message.contains("\"Low\""), "{message}");
        assert!(message.contains("bring_to_front"), "{message}");
        let data = published(refused);
        assert_eq!(data["code"], "background_unavailable");
        assert_eq!(data["reason"], "popup_menu_would_raise_window");
        assert_eq!(data["effect"], "refused");
        assert_eq!(data["current_value"], "Low");
        assert_eq!(data["type_select"], "app_not_active");
        assert_eq!(data["escalation"]["recommended"], "foreground");
    }

    #[test]
    fn a_refused_context_menu_points_at_the_menu_bar() {
        let refused = refusal(
            7,
            42,
            &describe(None, "AXButton", "Context"),
            RaisingMenu::Context,
            "right-clicking",
            None,
        );
        let message = refused.to_string();
        assert!(
            message.contains("the AXButton \"Context\" at that point"),
            "{message}"
        );
        assert!(message.contains("invoke_menu"), "{message}");
        let data = published(refused);
        assert_eq!(data["reason"], "context_menu_would_raise_window");
        assert!(data.get("current_value").is_none());
    }

    #[test]
    fn a_refused_popup_key_or_click_points_at_set_value() {
        let refused = refusal(
            7,
            42,
            &describe(Some(1), "AXPopUpButton", "Team"),
            RaisingMenu::Open,
            "pressing \"down\"",
            Some("Choose a team"),
        );
        let message = refused.to_string();
        assert!(
            message.contains("pressing \"down\" on [1] AXPopUpButton \"Team\""),
            "{message}"
        );
        assert!(message.contains("set_value"), "{message}");
        let data = published(refused);
        assert_eq!(data["code"], "background_unavailable");
        assert_eq!(data["reason"], "popup_menu_would_raise_window");
        assert_eq!(data["current_value"], "Choose a team");
    }
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Browser window chrome via Accessibility. Never cross AXWebArea, open
//! menus, type into the address field or query a scripting dictionary.

use super::{
    batch::copy_string_attrs_within,
    bindings::*,
    enablement::{ensure_chromium_ax_enabled_within, ChromiumEnablement, WebContentWaitBudget},
};
use cua_driver_core::{
    browser::tabs::{
        address_field, BrowserQuery, BrowserReport, TabDecision, TabStrip, MAX_DEPTH, MAX_ELEMENTS,
    },
    os::Refusal,
};
use std::time::Duration;

fn timeout(query: &BrowserQuery<'_>) -> Option<f32> {
    let left = query.remaining();
    (!left.is_zero()).then(|| left.as_secs_f32().min(0.1))
}

fn selected(tab: &Ax) -> Option<bool> {
    // Safari and Chromium can expose an AXRadioButton with numeric AXValue.
    unsafe { copy_bool_attr(**tab, "AXSelected").or_else(|| copy_bool_attr(**tab, "AXValue")) }
}

fn tab_control(role: &str, subrole: &str, in_group: bool) -> bool {
    matches!(role, "AXTab" | "AXTabButton")
        || subrole == "AXTabButton"
        || (role == "AXRadioButton" && in_group)
}

fn read(query: &BrowserQuery<'_>) -> Option<TabStrip<Ax>> {
    let pid = query.pid.try_into().ok()?;
    let id = query.window_id.try_into().ok()?;
    let app = Ax::app_within(pid, timeout(query)?)?;
    let deadline = Some(query.deadline);
    // SAFETY: app, window, stack entries and tab handles all own their
    // references. The batch helper clamps each call to the walk deadline.
    unsafe {
        if matches!(
            ensure_chromium_ax_enabled_within(pid, *app, deadline, WebContentWaitBudget::Snapshot),
            ChromiumEnablement::Stopped(_)
        ) {
            return None;
        }
        app.set_timeout(timeout(query)?);
        let windows = copy_elements_limited(*app, "AXWindows", MAX_ELEMENTS).ok()?;
        let mut budget = query.budget();
        let mut target = None;
        for window in windows {
            if !budget.admit() {
                return None;
            }
            window.set_timeout(timeout(query)?);
            if ax_get_window_id(*window) == Some(id) {
                target = Some(window);
                break;
            }
        }
        let window = target?;
        let mut strip = TabStrip::new(&copy_string_attr(*window, "AXTitle")?)?;
        for attr in [
            "AXPrivateBrowsing",
            "AXIsPrivateBrowsing",
            "AXIsPrivate",
            "AXIncognito",
            "AXGuest",
        ] {
            if strip.is_private() {
                return Some(strip);
            }
            window.set_timeout(timeout(query)?);
            if let Some(value) = read_optional_attr(*window, attr).ok()? {
                if bool_of(&value)? {
                    strip.mark_private();
                }
            }
        }
        if strip.is_private() {
            return Some(strip);
        }
        window.set_timeout(timeout(query)?);
        let document = read_optional_attr(*window, "AXDocument")
            .ok()?
            .and_then(|v| string_of(&v).or_else(|| url_of(&v)))
            .filter(|s| !s.is_empty());
        let has_document = document.is_some();
        if let Some(value) = document {
            strip.document(value);
        }
        let mut stack = vec![(window, 0, false)];
        while let Some((node, depth, in_group)) = stack.pop() {
            if depth > MAX_DEPTH || !budget.admit() || query.remaining().is_zero() {
                return None;
            }
            let ([role, subrole, title, description, ident, placeholder, help], stop) =
                copy_string_attrs_within(
                    *node,
                    [
                        "AXRole",
                        "AXSubrole",
                        "AXTitle",
                        "AXDescription",
                        "AXIdentifier",
                        "AXPlaceholderValue",
                        "AXHelp",
                    ],
                    deadline,
                );
            if stop.is_some() {
                return None;
            }
            let role = role.as_deref()?;
            node.set_timeout(timeout(query)?);
            if matches!(role, "AXWebArea" | "AXDocument") {
                if !has_document {
                    if let Some(url) = copy_url_attr(*node) {
                        strip.document(url);
                    }
                }
                continue;
            }
            if matches!(
                role,
                "AXMenu" | "AXMenuBar" | "AXMenuItem" | "AXSheet" | "AXDialog"
            ) {
                continue;
            }
            let mut address = false;
            for label in [&title, &description, &ident, &placeholder, &help]
                .into_iter()
                .flatten()
            {
                strip.note(label);
                address |= address_field(label);
            }
            // AppKit labels can have only AXValue. Check browser chrome
            // for a privacy indicator without reading an arbitrary edit.
            if role == "AXStaticText" {
                if let Some(value) = read_optional_attr(*node, "AXValue")
                    .ok()?
                    .and_then(|v| string_of(&v))
                {
                    strip.note(&value);
                }
            }
            if strip.is_private() {
                return Some(strip);
            }
            let subrole = subrole.as_deref().unwrap_or_default();
            if tab_control(role, subrole, in_group) {
                let label = title
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .or(description.as_deref());
                strip.tab(query, &node, label, selected(&node), node.clone());
                continue;
            }
            if matches!(role, "AXTextField" | "AXComboBox" | "AXSearchField") {
                if address
                    && subrole != "AXSecureTextField"
                    && copy_bool_attr(*node, "AXFocused") == Some(false)
                {
                    if let Some(value) = copy_string_attr(*node, "AXValue") {
                        strip.address(value);
                    }
                }
                continue;
            }
            let group = matches!(role, "AXTabGroup" | "AXTabBar") || subrole == "AXTabBar";
            let limit = MAX_ELEMENTS - stack.len();
            let mut children = copy_elements_limited(*node, "AXChildren", limit + 1).ok()?;
            // Some AppKit groups list their radio buttons only under AXTabs.
            if group {
                node.set_timeout(timeout(query)?);
                for tab in copy_elements_limited(*node, "AXTabs", limit + 1).ok()? {
                    if !children.contains(&tab) {
                        children.push(tab);
                    }
                }
            }
            if children.len() > limit {
                return None;
            }
            stack.extend(
                children
                    .into_iter()
                    .rev()
                    .map(|n| (n, depth + 1, group || in_group)),
            );
        }
        Some(strip)
    }
}

pub(crate) fn inspect(query: &BrowserQuery<'_>) -> Result<BrowserReport, Refusal> {
    let Some(strip) = read(query) else {
        return query.unknown();
    };
    let tab = match query.resolve(strip)? {
        TabDecision::Report(report) => return Ok(report),
        TabDecision::Select(tab) => tab,
    };
    let Some(seconds) = timeout(query) else {
        return query.unknown();
    };
    tab.set_timeout(seconds);
    // A tab may have been detached or moved to another window since the walk.
    let same_window = || unsafe {
        let Some(window) = copy_element_attr(*tab, "AXWindow") else {
            return false;
        };
        let Some(seconds) = timeout(query) else {
            return false;
        };
        window.set_timeout(seconds);
        ax_get_window_id(*window).map(u64::from) == Some(query.window_id)
    };
    if !same_window() {
        return query.unknown();
    }
    query.admit_selection(|pid| {
        let (sec, usec) = super::enablement::live_process_start_stamp(pid.try_into().ok()?)?;
        Some(sec * 1_000_000 + usec)
    })?;
    if unsafe { perform_action(*tab, "AXPress") } == kAXErrorSuccess {
        while let Some(seconds) = timeout(query) {
            tab.set_timeout(seconds);
            if selected(&tab) == Some(true) {
                return query.confirmed(same_window());
            }
            std::thread::sleep(Duration::from_millis(15).min(query.remaining()));
        }
    }
    query.confirmed(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_radios_and_tab_close_buttons_are_not_tabs() {
        assert!(!tab_control("AXRadioButton", "", false));
        assert!(!tab_control("AXButton", "AXCloseButton", true));
        assert!(tab_control("AXRadioButton", "", true));
        assert!(tab_control("AXRadioButton", "AXTabButton", false));
        assert!(tab_control("AXButton", "AXTabButton", true));
    }
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Read only the browser's UIA controls. Never request a subtree, navigate
//! into a Document or cache text values for arbitrary controls.

use super::nav::{self, Client};
use cua_driver_core::{
    browser::tabs::{
        address_field, BrowserQuery, BrowserReport, TabDecision, TabStrip, MAX_DEPTH, MAX_ELEMENTS,
    },
    os::Refusal,
};
use std::time::Duration;
use windows::Win32::{
    Foundation::HWND,
    System::{
        Ole::{
            SafeArrayDestroy, SafeArrayGetDim, SafeArrayGetElement, SafeArrayGetElemsize,
            SafeArrayGetLBound, SafeArrayGetUBound, SafeArrayGetVartype,
        },
        Variant::VT_I4,
    },
    UI::Accessibility::*,
};

// Runtime IDs are provider identities. Neither a COM pointer nor a tab's
// index/name survives a new UIA client, a rename or a reorder reliably.
unsafe fn runtime_id(element: &IUIAutomationElement) -> Option<Vec<i32>> {
    let array = element.GetRuntimeId().ok()?;
    if array.is_null() {
        return None;
    }
    let id = (|| {
        if SafeArrayGetDim(array) != 1
            || SafeArrayGetVartype(array).ok()? != VT_I4
            || SafeArrayGetElemsize(array) != size_of::<i32>() as u32
        {
            return None;
        }
        let start = SafeArrayGetLBound(array, 1).ok()?;
        let end = SafeArrayGetUBound(array, 1).ok()?;
        if !(0..64).contains(&end.checked_sub(start)?) {
            return None;
        }
        (start..=end)
            .map(|index| {
                let mut value = 0i32;
                SafeArrayGetElement(array, &index, std::ptr::addr_of_mut!(value).cast()).ok()?;
                Some(value)
            })
            .collect()
    })();
    let _ = SafeArrayDestroy(array);
    id
}

unsafe fn read(
    client: &Client,
    query: &BrowserQuery<'_>,
) -> Option<TabStrip<IUIAutomationElement>> {
    let cache = client.automation.CreateCacheRequest().ok()?;
    cache.SetTreeScope(TreeScope_Element).ok()?;
    cache.SetTreeFilter(&client.view).ok()?;
    for property in [
        UIA_ControlTypePropertyId,
        UIA_NamePropertyId,
        UIA_AutomationIdPropertyId,
        UIA_HelpTextPropertyId,
        UIA_ProcessIdPropertyId,
    ] {
        cache.AddProperty(property).ok()?;
    }
    let hwnd = HWND(usize::try_from(query.window_id).ok()? as *mut _);
    let root = client
        .automation
        .ElementFromHandleBuildCache(hwnd, &cache)
        .ok()?;
    if root.CurrentNativeWindowHandle().ok()? != hwnd
        || root.CachedProcessId().ok()? as u32 != query.pid
    {
        return None;
    }
    let mut strip = TabStrip::new(&root.CachedName().ok()?.to_string())?;
    let mut stack = vec![(root, 0, false)];
    let mut budget = query.budget();
    let mut count = 1;
    while let Some((node, depth, in_strip)) = stack.pop() {
        if strip.is_private() {
            break;
        }
        if depth > MAX_DEPTH || !budget.admit() || query.remaining().is_zero() {
            return None;
        }
        let role = node.CachedControlType().ok()?;
        if [
            UIA_DocumentControlTypeId,
            UIA_MenuBarControlTypeId,
            UIA_MenuControlTypeId,
            UIA_MenuItemControlTypeId,
            UIA_ToolTipControlTypeId,
        ]
        .contains(&role)
            || node.CachedProcessId().ok()? as u32 != query.pid
        {
            continue;
        }
        let name = node.CachedName().ok()?.to_string();
        let id = node.CachedAutomationId().ok()?.to_string();
        let help = node.CachedHelpText().ok()?.to_string();
        let labels = [&name, &id, &help];
        for label in labels {
            strip.note(label);
        }
        if strip.is_private() {
            break;
        }
        if role == UIA_TabItemControlTypeId && in_strip {
            let selected = node
                .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                    UIA_SelectionItemPatternId,
                )
                .and_then(|p| p.CurrentIsSelected())
                .ok()
                .map(|s| s.as_bool());
            strip.tab(query, &runtime_id(&node)?, Some(&name), selected, node);
            continue;
        }
        if role == UIA_EditControlTypeId {
            if labels.iter().any(|s| address_field(s))
                && !node.CurrentIsPassword().ok()?.as_bool()
                && !node.CurrentHasKeyboardFocus().ok()?.as_bool()
            {
                if let Ok(value) = node
                    .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .and_then(|p| p.CurrentValue())
                {
                    strip.address(value.to_string());
                }
            }
            continue;
        }
        let group = in_strip || role == UIA_TabControlTypeId;
        let at = stack.len();
        client
            .visit_level(&node, &cache, |child| {
                count += 1;
                if count > MAX_ELEMENTS || query.remaining().is_zero() {
                    return false;
                }
                stack.push((child.clone(), depth + 1, group));
                true
            })
            .ok()?;
        if count > MAX_ELEMENTS || query.remaining().is_zero() {
            return None;
        }
        stack[at..].reverse();
    }
    Some(strip)
}

unsafe fn owns_tab(client: &Client, query: &BrowserQuery<'_>, tab: &IUIAutomationElement) -> bool {
    let mut node = tab.clone();
    for _ in 0..=MAX_DEPTH {
        if query.remaining().is_zero()
            || node.CurrentProcessId().ok().map(|p| p as u32) != Some(query.pid)
        {
            return false;
        }
        if node
            .CurrentNativeWindowHandle()
            .is_ok_and(|hwnd| hwnd.0 as u64 == query.window_id)
        {
            return true;
        }
        let Ok(parent) = client.walker.GetParentElement(&node) else {
            return false;
        };
        node = parent;
    }
    false
}

pub(crate) fn inspect(query: &BrowserQuery<'_>) -> Result<BrowserReport, Refusal> {
    // SAFETY: all UIA objects stay on this COM-initialized worker. No raw
    // pointers are retained or transferred to the SDK.
    nav::with_client(|client| unsafe {
        let Some(strip) = read(client, query) else {
            return query.unknown();
        };
        let tab = match query.resolve(strip)? {
            TabDecision::Report(report) => return Ok(report),
            TabDecision::Select(tab) => tab,
        };
        let Ok(pattern) = tab
            .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
        else {
            return query.unknown();
        };
        if !owns_tab(client, query, &tab) {
            return query.unknown();
        }
        query.admit_selection(crate::win32::apps::process_started)?;
        if pattern.Select().is_ok() {
            while !query.remaining().is_zero() {
                if pattern.CurrentIsSelected().is_ok_and(|s| s.as_bool()) {
                    return query.confirmed(owns_tab(client, query, &tab));
                }
                std::thread::sleep(Duration::from_millis(15).min(query.remaining()));
            }
        }
        query.confirmed(false)
    })
    .unwrap_or_else(|_| query.unknown())
}

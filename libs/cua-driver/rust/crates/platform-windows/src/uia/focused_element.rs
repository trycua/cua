// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The focused element with the patterns that input routing cares about.

use cua_driver_core::os_backend::ReportedFocus;
use windows::core::Interface as _;
use windows::Win32::UI::Accessibility::{
    IUIAutomationValuePattern, UIA_ExpandCollapsePatternId, UIA_InvokePatternId,
    UIA_LegacyIAccessiblePatternId, UIA_SelectionItemPatternId, UIA_TextPatternId,
    UIA_TogglePatternId, UIA_ValuePatternId, UIA_PATTERN_ID,
};

const PATTERNS: [(UIA_PATTERN_ID, &str); 7] = [
    (UIA_ValuePatternId, "Value"),
    (UIA_InvokePatternId, "Invoke"),
    (UIA_TextPatternId, "Text"),
    (UIA_TogglePatternId, "Toggle"),
    (UIA_ExpandCollapsePatternId, "ExpandCollapse"),
    (UIA_SelectionItemPatternId, "SelectionItem"),
    (UIA_LegacyIAccessiblePatternId, "LegacyIAccessible"),
];

/// `None` when UI Automation is unavailable or nothing has the focus.
pub(crate) fn read() -> Option<ReportedFocus> {
    let read = super::nav::with_client(|client| {
        let focused = unsafe { client.automation.GetFocusedElement() }.ok()?;
        let supported_patterns: Vec<_> = PATTERNS
            .into_iter()
            .filter(|(id, _)| unsafe { focused.GetCurrentPattern(*id) }.is_ok())
            .map(|(_, name)| name)
            .collect();
        let value = supported_patterns.contains(&"Value").then(|| unsafe {
            focused
                .GetCurrentPattern(UIA_ValuePatternId)
                .and_then(|pattern| pattern.cast::<IUIAutomationValuePattern>())
                .and_then(|value| value.CurrentIsReadOnly())
        });
        let text = |read: windows::core::Result<windows::core::BSTR>| {
            read.map(|text| text.to_string()).unwrap_or_default()
        };
        Some(ReportedFocus {
            name: text(unsafe { focused.CurrentName() }),
            class_name: text(unsafe { focused.CurrentClassName() }),
            control_type_id: unsafe { focused.CurrentControlType() }.map_or(0, |kind| kind.0),
            supported_patterns,
            value_pattern_is_read_only: value
                .and_then(|read_only| read_only.ok())
                .map(|read_only| read_only.as_bool()),
        })
    });
    read.ok().flatten()
}

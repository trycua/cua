// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Clicking an element through its UI Automation patterns, off the input queue.

use super::snapshot::RetainedElement;
use cua_driver_core::action_record::ActionTransport;
use windows::Win32::UI::Accessibility::{
    UIA_ButtonControlTypeId, UIA_PaneControlTypeId, UIA_CONTROLTYPE_ID,
};

/// How one UIA pattern action on a clicked element ended.
pub(crate) enum PatternAction {
    /// The element does not offer the pattern.
    Unsupported,
    Done,
    Failed(String),
    /// The call started and the app's handler has not returned yet.
    HandlerRunning,
    /// The provider did not answer in time; nothing was sent.
    NoResponse,
}

/// Run one pattern action on `element` under the pattern-action deadline.
fn run_pattern<P: windows::core::Interface + 'static>(
    element: RetainedElement,
    hwnd: u64,
    pattern_id: windows::Win32::UI::Accessibility::UIA_PATTERN_ID,
    act: fn(&P) -> windows::core::Result<()>,
) -> PatternAction {
    use crate::uia::windows_enum::{
        run_pattern_action_with_deadline, PatternActionWait, PATTERN_ACTION_TIMEOUT,
    };
    use windows::core::Interface;
    use windows::Win32::UI::Accessibility::IUIAutomationElement;
    let wait = run_pattern_action_with_deadline(
        "element pattern action",
        PATTERN_ACTION_TIMEOUT,
        move |start| {
            // `element` holds the reference; this view must not release it.
            let view = std::mem::ManuallyDrop::new(unsafe {
                IUIAutomationElement::from_raw(element.as_ptr() as *mut _)
            });
            let Some(pattern) = unsafe { view.GetCurrentPattern(pattern_id) }
                .ok()
                .and_then(|pattern| pattern.cast::<P>().ok())
            else {
                return PatternAction::Unsupported;
            };
            if !start.begin() {
                return PatternAction::NoResponse;
            }
            match crate::uia::fg_bypass::run_with_uwp_bypass(hwnd as isize, || act(&pattern)) {
                Ok(()) => PatternAction::Done,
                Err(error) => PatternAction::Failed(error.to_string()),
            }
        },
    );
    match wait {
        PatternActionWait::Finished(outcome) => outcome,
        PatternActionWait::Started => PatternAction::HandlerRunning,
        PatternActionWait::NotStarted => PatternAction::NoResponse,
    }
}

/// Read the control type and, for a dialog button, its current native
/// handle. Both reads share the pattern-action deadline.
pub(crate) fn click_control(
    element: RetainedElement,
    dialog: bool,
) -> Option<(UIA_CONTROLTYPE_ID, Option<u64>)> {
    use crate::uia::windows_enum::{
        run_pattern_action_with_deadline, PatternActionWait, PATTERN_ACTION_TIMEOUT,
    };
    use windows::core::Interface;
    use windows::Win32::UI::Accessibility::IUIAutomationElement;
    let wait = run_pattern_action_with_deadline(
        "element control type",
        PATTERN_ACTION_TIMEOUT,
        move |_| {
            // `element` holds the reference; this view must not release it.
            let view = std::mem::ManuallyDrop::new(unsafe {
                IUIAutomationElement::from_raw(element.as_ptr() as *mut _)
            });
            let kind = unsafe { view.CurrentControlType() }.unwrap_or_default();
            // The cached native handle alone cannot authorize a focus change.
            // Re-read it under the same provider deadline for dialog buttons.
            let button = if dialog
                && (kind == UIA_ButtonControlTypeId
                    || kind == UIA_PaneControlTypeId
                    || kind == UIA_CONTROLTYPE_ID(0))
            {
                element.native_window_handle()
            } else {
                None
            };
            (kind, button)
        },
    );
    match wait {
        PatternActionWait::Finished(control_type) => Some(control_type),
        PatternActionWait::Started | PatternActionWait::NotStarted => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClickPattern {
    Invoke,
    Toggle,
    SelectionItem,
    ExpandCollapse,
    /// Only an explicit `action:"collapse"` runs this.
    Collapse,
}

impl ClickPattern {
    /// Run it on `element`, and name it and its route.
    pub(crate) fn run(
        self,
        element: RetainedElement,
        hwnd: u64,
    ) -> (&'static str, ActionTransport, PatternAction) {
        use windows::Win32::UI::Accessibility::{
            IUIAutomationExpandCollapsePattern as ExpandCollapse,
            IUIAutomationInvokePattern as Invoke, IUIAutomationSelectionItemPattern as Selection,
            IUIAutomationTogglePattern as Toggle, UIA_ExpandCollapsePatternId, UIA_InvokePatternId,
            UIA_SelectionItemPatternId, UIA_TogglePatternId,
        };
        match self {
            Self::Invoke => (
                "Invoke",
                ActionTransport::WindowsUiaInvoke,
                run_pattern(element, hwnd, UIA_InvokePatternId, |p: &Invoke| unsafe {
                    p.Invoke()
                }),
            ),
            Self::Toggle => (
                "Toggle",
                ActionTransport::WindowsUiaToggle,
                run_pattern(element, hwnd, UIA_TogglePatternId, |p: &Toggle| unsafe {
                    p.Toggle()
                }),
            ),
            Self::SelectionItem => (
                "SelectionItem.Select",
                ActionTransport::WindowsUiaSelection,
                run_pattern(
                    element,
                    hwnd,
                    UIA_SelectionItemPatternId,
                    |p: &Selection| unsafe { p.Select() },
                ),
            ),
            Self::ExpandCollapse => (
                "ExpandCollapse.Expand",
                ActionTransport::WindowsUiaExpandCollapse,
                run_pattern(
                    element,
                    hwnd,
                    UIA_ExpandCollapsePatternId,
                    |p: &ExpandCollapse| unsafe { p.Expand() },
                ),
            ),
            Self::Collapse => (
                "ExpandCollapse.Collapse",
                ActionTransport::WindowsUiaExpandCollapse,
                run_pattern(
                    element,
                    hwnd,
                    UIA_ExpandCollapsePatternId,
                    |p: &ExpandCollapse| unsafe { p.Collapse() },
                ),
            ),
        }
    }
}

/// The pattern for an explicit `action` on a UIA element.
/// Select replaces the whole selection, so a modified, repeated or non-left
/// select stays a real click.
pub(crate) fn explicit_action_pattern(action: &str, plain_click: bool) -> Option<ClickPattern> {
    match action {
        "select" if plain_click => Some(ClickPattern::SelectionItem),
        "expand" => Some(ClickPattern::ExpandCollapse),
        "collapse" => Some(ClickPattern::Collapse),
        _ => None,
    }
}

/// Whether `action` has no MSAA equivalent. A non-plain select is a real click.
pub(crate) fn action_needs_uia(action: &str, plain_click: bool) -> bool {
    action == "collapse" || (action == "select" && plain_click)
}

/// Whether an element click may run UIA patterns instead of real input.
pub(crate) fn click_uses_patterns(
    action: &str,
    button: &str,
    count: usize,
    plain_click: bool,
) -> bool {
    matches!(button, "left" | "middle") && count == 1 && (action != "select" || plain_click)
}

/// The order in which a single element click tries UIA patterns. A click on a
/// list, tree or tab item selects it, so those try SelectionItem first. Their
/// Invoke runs the item's default action, not a click: WinForms and the MSAA
/// proxy give every list item an Invoke, and a WinForms ListBox item's Invoke
/// only focuses it, so Invoke-first reported success with nothing selected. Everything
/// else keeps Invoke first: buttons and links, then Toggle for checkboxes, then
/// SelectionItem for radio buttons, then ExpandCollapse for combo boxes.
pub(crate) fn click_pattern_order(
    control_type: windows::Win32::UI::Accessibility::UIA_CONTROLTYPE_ID,
) -> [ClickPattern; 4] {
    use windows::Win32::UI::Accessibility::{
        UIA_ListItemControlTypeId, UIA_TabItemControlTypeId, UIA_TreeItemControlTypeId,
    };
    use ClickPattern::*;
    if [
        UIA_ListItemControlTypeId,
        UIA_TreeItemControlTypeId,
        UIA_TabItemControlTypeId,
    ]
    .contains(&control_type)
    {
        [SelectionItem, Invoke, Toggle, ExpandCollapse]
    } else {
        [Invoke, Toggle, SelectionItem, ExpandCollapse]
    }
}

/// Fire UIA `InvokePattern.Invoke()` `count` times (min 2) in rapid succession
/// on a cached WinUI3 element. Two rapid Invokes land within the system
/// double-click time, so a Button's Click handler folds them into a
/// double-click (the harness records `last_action=double_click`).
///
/// This is the **only** background actuator that lands on a WinUI3 element: the
/// content island ignores posted `WM_*BUTTON` messages (measured: a posted
/// secondary click never fires `RightTapped`), and the synthetic pen/touch
/// injector click-activates the frame (8/8 foreground steals). UIA delivery
/// goes through the accessibility channel, not the input queue.
///
/// Contract: a XAML `Invoke` handler calls `SetFocus()` → `SetForegroundWindow(self)`,
/// which the `EnableWindow` UWP bypass does NOT gate (measured: a bare double
/// Invoke stole foreground). We therefore hold the frame **non-activatable**
/// (`WS_EX_NOACTIVATE`, via `NoActivateGuard`) for the whole burst, which is
/// what makes Windows refuse the self-activation — the same guard the click handler
/// already relies on for single-click. Runs blocking COM, so call inside
/// `spawn_blocking`. Returns `Some(Ok)` on success, `Some(Err)` if Invoke
/// failed, `None` if the element isn't cached or has no InvokePattern.
pub(crate) fn multi_invoke(
    element: &RetainedElement,
    hwnd: u64,
    count: usize,
) -> Option<anyhow::Result<()>> {
    if !element.is_uia() {
        return None;
    }
    let ptr = element.as_ptr();
    use windows::core::Interface;
    use windows::Win32::UI::Accessibility::{
        IUIAutomationElement, IUIAutomationInvokePattern, UIA_InvokePatternId,
    };
    // Hold the frame non-activatable so the XAML Invoke handler's
    // SetFocus()→SetForegroundWindow(self) is refused for the whole burst.
    let _noact =
        crate::input::NoActivateGuard::arm(windows::Win32::Foundation::HWND(hwnd as *mut _));
    let elem: IUIAutomationElement = unsafe { IUIAutomationElement::from_raw(ptr as *mut _) };
    let outcome: Option<anyhow::Result<()>> = (|| {
        let pattern = unsafe { elem.GetCurrentPattern(UIA_InvokePatternId) }.ok()?;
        let inv = pattern.cast::<IUIAutomationInvokePattern>().ok()?;
        let n = count.max(2);
        let mut res = Ok(());
        for i in 0..n {
            let r = crate::uia::fg_bypass::run_with_uwp_bypass(hwnd as isize, || unsafe {
                inv.Invoke()
            });
            if let Err(e) = r {
                res = Err(anyhow::anyhow!("UIA Invoke #{i}: {e}"));
                break;
            }
            if i + 1 < n {
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
        }
        Some(res)
    })();
    // The cache owns this element's ref (AddRef'd under the cache lock by
    // get_element_retained); `from_raw` took ownership without AddRef, so forget
    // it to avoid double-releasing the cache's ref.
    std::mem::forget(elem);
    outcome
}

#[cfg(test)]
mod explicit_action_tests {
    use super::{action_needs_uia, click_uses_patterns, explicit_action_pattern, ClickPattern::*};

    #[test]
    fn each_explicit_action_runs_its_own_pattern() {
        for (action, expected) in [
            ("select", Some(SelectionItem)),
            ("expand", Some(ExpandCollapse)),
            ("collapse", Some(Collapse)),
            ("invoke", None),
            ("", None),
        ] {
            assert_eq!(explicit_action_pattern(action, true), expected, "{action}");
        }
    }

    #[test]
    fn a_select_that_is_not_a_plain_click_stays_real_input() {
        assert_eq!(explicit_action_pattern("select", false), None);
        assert!(!action_needs_uia("select", false));
        assert!(action_needs_uia("select", true));
        assert!(action_needs_uia("collapse", false));
        assert!(!action_needs_uia("expand", true));
        assert!(!click_uses_patterns("select", "middle", 1, false));
        assert!(click_uses_patterns("select", "left", 1, true));
        assert!(click_uses_patterns("", "middle", 1, false));
        assert!(!click_uses_patterns("", "left", 2, false));
        assert!(!click_uses_patterns("", "right", 1, false));
    }
}

#[cfg(test)]
mod click_pattern_order_tests {
    use super::{click_pattern_order, ClickPattern::*};
    use windows::Win32::UI::Accessibility::{
        UIA_ButtonControlTypeId, UIA_CheckBoxControlTypeId, UIA_ListItemControlTypeId,
        UIA_RadioButtonControlTypeId, UIA_TabItemControlTypeId, UIA_TreeItemControlTypeId,
    };

    #[test]
    fn item_clicks_select_before_invoking() {
        for item in [
            UIA_ListItemControlTypeId,
            UIA_TreeItemControlTypeId,
            UIA_TabItemControlTypeId,
        ] {
            assert_eq!(
                click_pattern_order(item),
                [SelectionItem, Invoke, Toggle, ExpandCollapse]
            );
        }
        for control in [
            UIA_ButtonControlTypeId,
            UIA_CheckBoxControlTypeId,
            UIA_RadioButtonControlTypeId,
        ] {
            assert_eq!(
                click_pattern_order(control),
                [Invoke, Toggle, SelectionItem, ExpandCollapse]
            );
        }
    }
}

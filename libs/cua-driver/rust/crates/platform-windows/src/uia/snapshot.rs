// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::UiaNode;
use cua_driver_core::observations::{Observations, SnapshotPayload};
use windows::core::Interface;
use windows::Win32::UI::Accessibility::{IAccessible, IUIAutomationElement};

pub type Snapshots = Observations<UiaSnapshot>;

#[derive(Debug)]
pub struct RetainedElement {
    ptr: usize,
    pub kind: SnapshotKind,
    pub center: (i32, i32),
    pub rect: Option<(i32, i32, i32, i32)>,
    pub msaa_role: Option<i32>,
    pub in_web_content: bool,
    pub read_while_minimized: bool,
    /// Internal only: whether this element qualifies for direct native posted
    /// clicks on Qt windows (never exposed in `get_window_state` JSON).
    pub(crate) qt_native_click: bool,
    /// Internal only: window rectangle verified stable across the tree walk,
    /// re-checked right before delivering a Qt native click.
    pub(crate) window_rect: Option<(i32, i32, i32, i32)>,
}

impl RetainedElement {
    pub fn as_ptr(&self) -> usize {
        self.ptr
    }

    pub fn is_uia(&self) -> bool {
        self.kind == SnapshotKind::Uia
    }

    pub fn focus_element(&self) -> anyhow::Result<()> {
        if !self.is_uia() {
            anyhow::bail!("element is an MSAA element, not a UIA element");
        }
        let element = unsafe { IUIAutomationElement::from_raw(self.ptr as *mut _) };
        let result = unsafe { element.SetFocus() };
        std::mem::forget(element);
        result.map_err(|e| anyhow::anyhow!("UIA SetFocus failed: {e}"))
    }

    /// The native control associated with the snapshot's rectangle. Looking
    /// it up by point now could silently substitute a newly covering sibling.
    pub(crate) fn cached_native_window_handle(&self) -> Option<u64> {
        if !self.is_uia() || self.ptr == 0 {
            return None;
        }
        // SAFETY: this retained reference owns the interface for the call.
        let element = std::mem::ManuallyDrop::new(unsafe {
            IUIAutomationElement::from_raw(self.ptr as *mut _)
        });
        unsafe { element.CachedNativeWindowHandle() }
            .ok()
            .filter(|handle| !handle.0.is_null())
            .map(|handle| handle.0 as u64)
    }

    pub(crate) fn cached_control_type(
        &self,
    ) -> Option<windows::Win32::UI::Accessibility::UIA_CONTROLTYPE_ID> {
        if !self.is_uia() || self.ptr == 0 {
            return None;
        }
        // SAFETY: this retained reference owns the interface for the call.
        let element = std::mem::ManuallyDrop::new(unsafe {
            IUIAutomationElement::from_raw(self.ptr as *mut _)
        });
        unsafe { element.CachedControlType() }.ok()
    }

    /// Whether this is a tab of the browser itself, not of a page it shows.
    pub(crate) fn is_browser_tab(&self) -> bool {
        !self.in_web_content
            && self.cached_control_type()
                == Some(windows::Win32::UI::Accessibility::UIA_TabItemControlTypeId)
    }

    /// Read the admitted element's own HWND without asking its provider to focus.
    /// Windowless UIA elements have no native keyboard message target.
    pub fn native_window_handle(&self) -> Option<u64> {
        if !self.is_uia() || self.ptr == 0 {
            return None;
        }
        let element = unsafe { IUIAutomationElement::from_raw(self.ptr as *mut _) };
        let hwnd = unsafe { element.CurrentNativeWindowHandle() }
            .ok()
            .map(|handle| handle.0 as usize as u64)
            .filter(|handle| *handle != 0);
        std::mem::forget(element);
        hwnd
    }

    /// The admitted element's own HWND or, for a windowless UIA element, the
    /// HWND of its nearest raw-view ancestor that has one.
    pub fn nearest_native_window_handle(&self) -> Option<u64> {
        if !self.is_uia() || self.ptr == 0 {
            return None;
        }
        let element = std::mem::ManuallyDrop::new(unsafe {
            IUIAutomationElement::from_raw(self.ptr as *mut _)
        });
        nearest_native_window(&element)
    }

    /// The element's live `IsEnabled`. `None` for an MSAA element or when UIA
    /// cannot read it.
    pub fn element_is_enabled(&self) -> Option<bool> {
        if !self.is_uia() || self.ptr == 0 {
            return None;
        }
        let element = std::mem::ManuallyDrop::new(unsafe {
            IUIAutomationElement::from_raw(self.ptr as *mut _)
        });
        unsafe { element.CurrentIsEnabled() }
            .ok()
            .map(|value| value.as_bool())
    }

    /// The element's live `IsKeyboardFocusable`. `None` for an MSAA element or
    /// when UIA cannot read it.
    pub fn element_is_keyboard_focusable(&self) -> Option<bool> {
        if !self.is_uia() || self.ptr == 0 {
            return None;
        }
        let element = std::mem::ManuallyDrop::new(unsafe {
            IUIAutomationElement::from_raw(self.ptr as *mut _)
        });
        unsafe { element.CurrentIsKeyboardFocusable() }
            .ok()
            .map(|value| value.as_bool())
    }

    pub fn element_has_keyboard_focus(&self) -> Option<bool> {
        if !self.is_uia() {
            return None;
        }
        let element = unsafe { IUIAutomationElement::from_raw(self.ptr as *mut _) };
        let focused = unsafe { element.CurrentHasKeyboardFocus() }
            .ok()
            .map(|value| value.as_bool());
        std::mem::forget(element);
        focused
    }

    /// The AutomationId of the element that contains this one.
    pub(crate) fn parent_automation_id(&self) -> Option<String> {
        if !self.is_uia() || self.ptr == 0 {
            return None;
        }
        // SAFETY: this retained reference owns the interface for the call.
        let element = std::mem::ManuallyDrop::new(unsafe {
            IUIAutomationElement::from_raw(self.ptr as *mut _)
        });
        let read = super::nav::with_client(|client| unsafe {
            let walker = client.automation.ControlViewWalker().ok()?;
            let parent = walker.GetParentElement(&*element).ok()?;
            Some(parent.CurrentAutomationId().ok()?.to_string())
        });
        read.ok().flatten()
    }
}

/// The element's own HWND or that of its nearest raw-view ancestor with one.
pub(super) fn nearest_native_window(element: &IUIAutomationElement) -> Option<u64> {
    let handle_of = |element: &IUIAutomationElement| {
        unsafe { element.CurrentNativeWindowHandle() }
            .ok()
            .map(|handle| handle.0 as usize as u64)
            .filter(|handle| *handle != 0)
    };
    handle_of(element).or_else(|| {
        let read = super::nav::with_client(|client| unsafe {
            let walker = client.automation.RawViewWalker().ok()?;
            let mut current = walker.GetParentElement(element).ok()?;
            for _ in 0..64 {
                if let Some(hwnd) = handle_of(&current) {
                    return Some(hwnd);
                }
                current = walker.GetParentElement(&current).ok()?;
            }
            None
        });
        read.ok().flatten()
    })
}

impl Clone for RetainedElement {
    fn clone(&self) -> Self {
        if self.ptr != 0 {
            unsafe {
                match self.kind {
                    SnapshotKind::Uia => {
                        let iface = IUIAutomationElement::from_raw(self.ptr as *mut _);
                        let dup = iface.clone();
                        std::mem::forget(iface);
                        std::mem::forget(dup);
                    }
                    SnapshotKind::Msaa => {
                        let iface = IAccessible::from_raw(self.ptr as *mut _);
                        let dup = iface.clone();
                        std::mem::forget(iface);
                        std::mem::forget(dup);
                    }
                }
            }
        }
        Self {
            ptr: self.ptr,
            kind: self.kind,
            center: self.center,
            rect: self.rect,
            msaa_role: self.msaa_role,
            in_web_content: self.in_web_content,
            read_while_minimized: self.read_while_minimized,
            qt_native_click: self.qt_native_click,
            window_rect: self.window_rect,
        }
    }
}

impl Drop for RetainedElement {
    fn drop(&mut self) {
        if self.ptr != 0 {
            unsafe {
                match self.kind {
                    SnapshotKind::Uia => drop(IUIAutomationElement::from_raw(self.ptr as *mut _)),
                    SnapshotKind::Msaa => drop(IAccessible::from_raw(self.ptr as *mut _)),
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotKind {
    Uia,
    Msaa,
}

pub struct UiaSnapshot {
    elements: Vec<RetainedElement>,
}

/// Determine whether a UIA node qualifies for Qt native posted clicks instead
/// of UIA `InvokePattern` (which can block in a modal dialog's nested event
/// loop). Requires a native non-Chromium `Qt*QWindowIcon` window with a stable
/// geometry across the walk, UIA snapshot kind, an enabled onscreen non-web
/// `Button` belonging to the walked root window (not an owned top-level window
/// spliced into its UIA subtree), actions containing `"invoke"` and only
/// `"invoke"` / `"set_value"`, and a valid bounding rectangle containing the
/// click center.
pub(crate) fn is_qt_native_click_eligible(
    node: &UiaNode,
    kind: SnapshotKind,
    is_qt_window: bool,
    window_rect: Option<(i32, i32, i32, i32)>,
) -> bool {
    kind == SnapshotKind::Uia
        && is_qt_window
        && window_rect.is_some()
        && node.control_type == "Button"
        && node.enabled == Some(true)
        && node.offscreen == Some(false)
        && !node.in_web_content
        && !node.in_other_window
        && node.actions.iter().any(|action| action == "invoke")
        && node
            .actions
            .iter()
            .all(|action| matches!(action.as_str(), "invoke" | "set_value"))
        && node.rect.is_some_and(|(left, top, right, bottom)| {
            node.center_x >= left
                && node.center_x < right
                && node.center_y >= top
                && node.center_y < bottom
        })
}

/// Read the live screen rectangle of `hwnd`, returning `None` if the handle is
/// invalid or its dimensions are non-positive.
pub(crate) fn read_window_rect(hwnd: u64) -> Option<(i32, i32, i32, i32)> {
    use windows::Win32::{
        Foundation::{HWND, RECT},
        UI::WindowsAndMessaging::GetWindowRect,
    };
    if hwnd == 0 {
        return None;
    }
    let mut rect = RECT::default();
    unsafe {
        GetWindowRect(HWND(hwnd as *mut _), &mut rect).ok()?;
    }
    (rect.right > rect.left && rect.bottom > rect.top).then_some((
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
    ))
}

impl UiaSnapshot {
    /// Take every walker reference out of `nodes`. Indexed nodes become the
    /// snapshot's elements; the rest (content-only rows) are released here.
    /// Each `element_ptr` is zeroed, so the nodes no longer own anything.
    pub fn from_nodes(nodes: &mut [UiaNode], kind: SnapshotKind) -> Self {
        Self::from_nodes_with_qt_context(nodes, kind, false, None)
    }

    /// Same as [`Self::from_nodes`], with Qt window classification and a
    /// walk-stable window rectangle used solely to compute internal
    /// `RetainedElement::qt_native_click` eligibility.
    pub fn from_nodes_with_qt_context(
        nodes: &mut [UiaNode],
        kind: SnapshotKind,
        is_qt_window: bool,
        window_rect: Option<(i32, i32, i32, i32)>,
    ) -> Self {
        let mut elements = Vec::new();
        for node in nodes.iter_mut() {
            let ptr = std::mem::take(&mut node.element_ptr);
            let qt_native_click =
                is_qt_native_click_eligible(node, kind, is_qt_window, window_rect);
            let element = RetainedElement {
                ptr,
                kind,
                center: (node.center_x, node.center_y),
                rect: node.rect,
                msaa_role: node.msaa_role,
                in_web_content: node.in_web_content,
                read_while_minimized: false,
                qt_native_click,
                window_rect: is_qt_window.then_some(window_rect).flatten(),
            };
            if node.element_index.is_some() {
                elements.push(element);
            } else {
                drop(element);
            }
        }
        Self { elements }
    }

    pub fn with_read_while_minimized(mut self, minimized: bool) -> Self {
        for element in &mut self.elements {
            element.read_while_minimized = minimized;
            if minimized {
                element.qt_native_click = false;
                element.window_rect = None;
            }
        }
        self
    }
}

impl SnapshotPayload for UiaSnapshot {
    type Element = RetainedElement;

    fn len(&self) -> usize {
        self.elements.len()
    }

    fn retain(&self, index: usize) -> Option<Self::Element> {
        self.elements
            .get(index)
            .filter(|element| element.ptr != 0)
            .cloned()
    }
}

#[cfg(test)]
#[path = "snapshot_uaf_repro.rs"]
mod snapshot_uaf_repro;

#[cfg(test)]
mod qt_native_click_tests {
    use super::*;

    fn plain_qt_button(actions: &[&str]) -> UiaNode {
        UiaNode {
            element_index: Some(0),
            control_type: "Button".into(),
            name: Some("Open Dialog".into()),
            value: None,
            automation_id: None,
            help_text: None,
            actions: actions.iter().map(|a| (*a).to_owned()).collect(),
            enabled: Some(true),
            offscreen: Some(false),
            selected: None,
            is_password: None,
            element_ptr: 0,
            center_x: 150,
            center_y: 80,
            rect: Some((100, 60, 200, 100)),
            msaa_role: None,
            depth: 1,
            parent_element_index: None,
            in_web_content: false,
            in_other_window: false,
        }
    }

    #[test]
    fn qt_native_click_accepts_invoke_and_invoke_plus_set_value_buttons() {
        let win_rect = Some((0, 0, 1200, 800));

        let mut invoke_only = vec![plain_qt_button(&["invoke"])];
        let snap1 = UiaSnapshot::from_nodes_with_qt_context(
            &mut invoke_only,
            SnapshotKind::Uia,
            true,
            win_rect,
        );
        let cloned1 = snap1.elements[0].clone();
        assert!(cloned1.qt_native_click);
        assert_eq!(cloned1.window_rect, win_rect);

        // Qt push/tool buttons frequently expose both InvokePattern and ValuePattern.
        let mut invoke_and_value = vec![plain_qt_button(&["invoke", "set_value"])];
        let snap2 = UiaSnapshot::from_nodes_with_qt_context(
            &mut invoke_and_value,
            SnapshotKind::Uia,
            true,
            win_rect,
        );
        assert!(snap2.elements[0].qt_native_click);
        assert_eq!(snap2.elements[0].window_rect, win_rect);
    }

    #[test]
    fn qt_native_click_rejects_non_plain_actions_web_content_and_non_buttons() {
        let win_rect = Some((0, 0, 1200, 800));

        for disallowed_actions in [
            &["toggle"][..],
            &["expand"][..],
            &["select"][..],
            &["set_value"][..],
            &["invoke", "toggle"][..],
            &["invoke", "expand"][..],
            &["invoke", "select"][..],
            &["invoke", "unknown"][..],
        ] {
            let mut nodes = vec![plain_qt_button(disallowed_actions)];
            let snap = UiaSnapshot::from_nodes_with_qt_context(
                &mut nodes,
                SnapshotKind::Uia,
                true,
                win_rect,
            );
            assert!(
                !snap.elements[0].qt_native_click,
                "actions {disallowed_actions:?} must not qualify"
            );
        }

        // Exclude web content inside a Qt window.
        let mut web = plain_qt_button(&["invoke"]);
        web.in_web_content = true;
        assert!(!is_qt_native_click_eligible(
            &web,
            SnapshotKind::Uia,
            true,
            win_rect
        ));

        // Exclude controls hosted in an owned top-level window spliced into the
        // owner's UIA tree (e.g. a modeless QDialog or floating QDockWidget).
        let mut owned_dialog_btn = plain_qt_button(&["invoke"]);
        owned_dialog_btn.in_other_window = true;
        assert!(!is_qt_native_click_eligible(
            &owned_dialog_btn,
            SnapshotKind::Uia,
            true,
            win_rect
        ));

        // Exclude non-Button control types.
        for role in ["CheckBox", "MenuItem", "SplitButton", "Edit", "Hyperlink"] {
            let mut other = plain_qt_button(&["invoke"]);
            other.control_type = role.into();
            assert!(
                !is_qt_native_click_eligible(&other, SnapshotKind::Uia, true, win_rect),
                "role {role} must not qualify"
            );
        }

        // Exclude offscreen, disabled, unknown visibility/enablement, missing or
        // out-of-bounds geometry, non-Qt windows, MSAA snapshots, and minimized walks.
        let mut offscreen = plain_qt_button(&["invoke"]);
        offscreen.offscreen = Some(true);
        assert!(!is_qt_native_click_eligible(
            &offscreen,
            SnapshotKind::Uia,
            true,
            win_rect
        ));
        offscreen.offscreen = None;
        assert!(!is_qt_native_click_eligible(
            &offscreen,
            SnapshotKind::Uia,
            true,
            win_rect
        ));

        let mut disabled = plain_qt_button(&["invoke"]);
        disabled.enabled = Some(false);
        assert!(!is_qt_native_click_eligible(
            &disabled,
            SnapshotKind::Uia,
            true,
            win_rect
        ));
        disabled.enabled = None;
        assert!(!is_qt_native_click_eligible(
            &disabled,
            SnapshotKind::Uia,
            true,
            win_rect
        ));

        let mut no_rect = plain_qt_button(&["invoke"]);
        no_rect.rect = None;
        assert!(!is_qt_native_click_eligible(
            &no_rect,
            SnapshotKind::Uia,
            true,
            win_rect
        ));

        let mut out_of_rect = plain_qt_button(&["invoke"]);
        out_of_rect.center_x = 200; // right boundary is exclusive
        assert!(!is_qt_native_click_eligible(
            &out_of_rect,
            SnapshotKind::Uia,
            true,
            win_rect
        ));

        let plain = plain_qt_button(&["invoke"]);
        assert!(!is_qt_native_click_eligible(
            &plain,
            SnapshotKind::Uia,
            false,
            win_rect
        ));
        assert!(!is_qt_native_click_eligible(
            &plain,
            SnapshotKind::Uia,
            true,
            None
        ));
        assert!(!is_qt_native_click_eligible(
            &plain,
            SnapshotKind::Msaa,
            true,
            win_rect
        ));

        // Default `from_nodes` (without Qt context) must leave qt_native_click unset.
        let mut default_nodes = vec![plain.clone()];
        let default_snap = UiaSnapshot::from_nodes(&mut default_nodes, SnapshotKind::Uia);
        assert!(!default_snap.elements[0].qt_native_click);
        assert_eq!(default_snap.elements[0].window_rect, None);

        let mut min_nodes = vec![plain];
        let min_snap = UiaSnapshot::from_nodes_with_qt_context(
            &mut min_nodes,
            SnapshotKind::Uia,
            true,
            win_rect,
        )
        .with_read_while_minimized(true);
        assert!(!min_snap.elements[0].qt_native_click);
        assert_eq!(min_snap.elements[0].window_rect, None);
    }
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::UiaNode;
use cua_driver_core::observations::{Observations, SnapshotPayload};
use windows::core::Interface;
use windows::Win32::UI::Accessibility::{IAccessible, IUIAutomationElement, UIA_EditControlTypeId};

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

    /// Whether this UIA element is Windows 11 / Server 2025 File Explorer's
    /// XAML address bar (`Edit` + `XAML` + `TextBox` inside `PART_AutoSuggestBox`
    /// or an address host, excluding search boxes and classic DirectUI/Win32 controls).
    pub(crate) fn is_explorer_address_bar(&self) -> bool {
        if !self.is_uia() || self.ptr == 0 {
            return false;
        }
        let element = std::mem::ManuallyDrop::new(unsafe {
            IUIAutomationElement::from_raw(self.ptr as *mut _)
        });
        let is_edit =
            unsafe { element.CurrentControlType() }.is_ok_and(|ct| ct == UIA_EditControlTypeId);
        if !is_edit {
            return false;
        }
        let framework_id = unsafe { element.CurrentFrameworkId() }
            .ok()
            .map(|s| s.to_string())
            .unwrap_or_default();
        if !framework_id.eq_ignore_ascii_case("xaml") {
            return false;
        }
        let class_name = unsafe { element.CurrentClassName() }
            .ok()
            .map(|s| s.to_string())
            .unwrap_or_default();
        if class_name != "TextBox" {
            return false;
        }
        let automation_id = unsafe { element.CurrentAutomationId() }
            .ok()
            .map(|s| s.to_string())
            .unwrap_or_default();
        let ancestors = super::nav::with_client(|client| unsafe {
            let Ok(walker) = client.automation.RawViewWalker() else {
                return Vec::new();
            };
            let mut out = Vec::new();
            let mut current = walker.GetParentElement(&*element).ok();
            for _ in 0..8 {
                let Some(node) = current else {
                    break;
                };
                let aid = node
                    .CurrentAutomationId()
                    .ok()
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                let cls = node
                    .CurrentClassName()
                    .ok()
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                let stop = cls == crate::explorer_handoff::EXPLORER_WINDOW_CLASS;
                out.push((aid, cls));
                if stop {
                    break;
                }
                current = walker.GetParentElement(&node).ok();
            }
            out
        })
        .unwrap_or_default();
        crate::value_focus::is_explorer_address_bar_identity(&crate::value_focus::ElementIdentity {
            is_edit,
            framework_id: &framework_id,
            class_name: &class_name,
            automation_id: &automation_id,
            ancestors: &ancestors,
        })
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

impl UiaSnapshot {
    /// Take every walker reference out of `nodes`. Indexed nodes become the
    /// snapshot's elements; the rest (content-only rows) are released here.
    /// Each `element_ptr` is zeroed, so the nodes no longer own anything.
    pub fn from_nodes(nodes: &mut [UiaNode], kind: SnapshotKind) -> Self {
        let mut elements = Vec::new();
        for node in nodes.iter_mut() {
            let ptr = std::mem::take(&mut node.element_ptr);
            let element = RetainedElement {
                ptr,
                kind,
                center: (node.center_x, node.center_y),
                rect: node.rect,
                msaa_role: node.msaa_role,
                in_web_content: node.in_web_content,
                read_while_minimized: false,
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

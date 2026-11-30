// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::UiaNode;
use cua_driver_core::snapshot_store::{SnapshotPayload, SnapshotStore};
use windows::core::Interface;
use windows::Win32::UI::Accessibility::{IAccessible, IUIAutomationElement};

pub type Snapshots = SnapshotStore<UiaSnapshot>;

#[derive(Debug)]
pub struct RetainedElement {
    ptr: usize,
    pub kind: SnapshotKind,
    pub center: (i32, i32),
    pub rect: Option<(i32, i32, i32, i32)>,
    pub msaa_role: Option<i32>,
    pub read_while_minimized: bool,
}

#[cfg(test)]
impl RetainedElement {
    pub(crate) fn detached(
        kind: SnapshotKind,
        center: (i32, i32),
        read_while_minimized: bool,
    ) -> Self {
        Self {
            ptr: 0,
            kind,
            center,
            rect: None,
            msaa_role: None,
            read_while_minimized,
        }
    }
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
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_MULTITHREADED,
        };
        use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};

        if !self.is_uia() || self.ptr == 0 {
            return None;
        }
        let handle_of = |element: &IUIAutomationElement| {
            unsafe { element.CurrentNativeWindowHandle() }
                .ok()
                .map(|handle| handle.0 as usize as u64)
                .filter(|handle| *handle != 0)
        };
        let element = unsafe { IUIAutomationElement::from_raw(self.ptr as *mut _) };
        let hwnd = handle_of(&element).or_else(|| {
            let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            // Every COM interface below drops inside this closure, before
            // CoUninitialize.
            let hwnd = (|| {
                let automation: IUIAutomation =
                    unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.ok()?;
                let walker = unsafe { automation.RawViewWalker() }.ok()?;
                let mut current = unsafe { walker.GetParentElement(&element) }.ok()?;
                for _ in 0..64 {
                    if let Some(hwnd) = handle_of(&current) {
                        return Some(hwnd);
                    }
                    current = unsafe { walker.GetParentElement(&current) }.ok()?;
                }
                None
            })();
            if com.is_ok() {
                unsafe { CoUninitialize() };
            }
            hwnd
        });
        std::mem::forget(element);
        hwnd
    }

    /// The element's live effective `IsEnabled`: false when the element or any
    /// control-view ancestor up to its nearest `Window` reports disabled, as
    /// the walk publishes it. `None` for an MSAA element or when UIA cannot
    /// read the element itself.
    pub fn element_is_enabled(&self) -> Option<bool> {
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_MULTITHREADED,
        };
        use windows::Win32::UI::Accessibility::{
            CUIAutomation, IUIAutomation, UIA_WindowControlTypeId,
        };

        if !self.is_uia() || self.ptr == 0 {
            return None;
        }
        let element = std::mem::ManuallyDrop::new(unsafe {
            IUIAutomationElement::from_raw(self.ptr as *mut _)
        });
        let is_window = |element: &IUIAutomationElement| {
            unsafe { element.CurrentControlType() }
                .is_ok_and(|control_type| control_type == UIA_WindowControlTypeId)
        };
        if !unsafe { element.CurrentIsEnabled() }.ok()?.as_bool() {
            return Some(false);
        }
        if is_window(&*element) {
            return Some(true);
        }
        let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // Every COM interface below drops inside this closure, before
        // CoUninitialize. An unreadable ancestor leaves the element's own state.
        let ancestor_disabled = (|| {
            let automation: IUIAutomation =
                unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.ok()?;
            let walker = unsafe { automation.ControlViewWalker() }.ok()?;
            let mut current = unsafe { walker.GetParentElement(&*element) }.ok()?;
            for _ in 0..64 {
                if !unsafe { current.CurrentIsEnabled() }.ok()?.as_bool() {
                    return Some(true);
                }
                if is_window(&current) {
                    return Some(false);
                }
                current = unsafe { walker.GetParentElement(&current) }.ok()?;
            }
            Some(false)
        })()
        .unwrap_or(false);
        if com.is_ok() {
            unsafe { CoUninitialize() };
        }
        Some(!ancestor_disabled)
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

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! How a UIA walk fetches children, and the client objects it does it with.
//!
//! A provider answers a `Children` or `Subtree` scope on its UI thread and
//! cannot be told to stop, so one whose children never end (the colour list in
//! Paint's "Edit colours" dialog) hangs its app on such a call. A walk
//! therefore reads one element per call, and the walk budget stops it. A
//! control type says nothing about how many children an element has, so the only
//! exceptions are two parts of Windows itself whose content is a fixed set:
//! - the ribbon, whose commands the app compiled in, and whose reading one by
//!   one cost most of a Paint read;
//! - a row of a DirectUI list, such as a file in Explorer, which holds one cell
//!   per column. The list itself is still read row by row.

use std::sync::OnceLock;

use cua_driver_core::accessibility::walk::visit_siblings;
use windows::core::{Interface, Result, BSTR, HRESULT};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::*;

use crate::win32::combo::class_name;

/// Control types that never have children, unless the element is a window:
/// Explorer hosts its whole address bar in a progress bar window. `Text` and
/// `Image` are not here: a WinForms `LinkLabel`, a WPF `TextBlock`, a web
/// `<label>` or heading and an image map all hold links and inputs.
const LEAVES: &[UIA_CONTROLTYPE_ID] = &[
    UIA_SeparatorControlTypeId,
    UIA_ThumbControlTypeId,
    UIA_ProgressBarControlTypeId,
];

/// The window class of the Windows ribbon framework's outermost pane.
const RIBBON: &str = "UIRibbonCommandBarDock";

/// The UIA framework id of the shell's private UI toolkit.
const DIRECT_UI: &str = "DirectUI";

/// The UIA framework id of Chromium and everything built on it.
const CHROMIUM: &str = "Chrome";

/// UIA client objects with nothing about any window in them.
pub(crate) struct Client {
    pub(crate) automation: IUIAutomation,
    pub(super) walker: IUIAutomationTreeWalker,
    /// What the walker visits, see [`view`]. A cache request that the walker
    /// fills needs it as its tree filter.
    pub(super) view: IUIAutomationCondition,
    /// Fetches one element with every property the node projection reads.
    pub(super) one: IUIAutomationCacheRequest,
    /// The same, for an element and everything below it.
    subtree: IUIAutomationCacheRequest,
    /// Every property was accepted, so a walk can be complete.
    pub(super) complete: bool,
}

// SAFETY: UIA client objects are free-threaded within the MTA. `client` shares
// one only between MTA threads.
unsafe impl Send for Client {}
unsafe impl Sync for Client {}

/// The control view, plus every Chromium element that can scroll. Chromium
/// leaves a scroll box with no role, name, focus or click handler out of the
/// control view, although it is the only element that scrolls its content.
/// Elsewhere such an element is a part of a control that scrolls by itself,
/// such as the viewer inside a WPF text box.
unsafe fn view(automation: &IUIAutomation) -> Result<IUIAutomationCondition> {
    let can_scroll = |property| automation.CreatePropertyCondition(property, &true.into());
    automation.CreateOrCondition(
        &automation.ControlViewCondition()?,
        &automation.CreateAndCondition(
            &automation
                .CreatePropertyCondition(UIA_FrameworkIdPropertyId, &BSTR::from(CHROMIUM).into())?,
            &automation.CreateOrCondition(
                &can_scroll(UIA_ScrollVerticallyScrollablePropertyId)?,
                &can_scroll(UIA_ScrollHorizontallyScrollablePropertyId)?,
            )?,
        )?,
    )
}

impl Client {
    unsafe fn new() -> Result<Self> {
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        let view = view(&automation)?;
        let one = automation.CreateCacheRequest()?;
        one.SetTreeScope(TreeScope_Element)?;
        one.SetTreeFilter(&view)?;
        let mut complete = true;
        for &property in super::NODE_PROPERTIES
            .iter()
            .chain(super::ACTIONS.iter().map(|(property, _)| property))
        {
            complete &= one.AddProperty(property).is_ok();
        }
        // Without it rows are read cell by cell, which changes no output.
        let _ = one.AddProperty(UIA_FrameworkIdPropertyId);
        let subtree = one.Clone()?;
        subtree.SetTreeScope(TreeScope_Subtree)?;
        Ok(Self {
            walker: automation.CreateTreeWalker(&view)?,
            view,
            automation,
            one,
            subtree,
            complete,
        })
    }

    /// Visit `element`'s children in the [`view`] in order until `visit` returns
    /// `false`. `loaded` says `element` was fetched with its descendants, and
    /// is passed on for each child. `Err` means a sibling could not be fetched.
    pub(super) unsafe fn visit_children(
        &self,
        element: &IUIAutomationElement,
        loaded: bool,
        mut visit: impl FnMut(&IUIAutomationElement, bool) -> bool,
    ) -> Result<()> {
        let window = element.CachedNativeWindowHandle().unwrap_or_default();
        let control_type = element.CachedControlType().unwrap_or_default();
        if window.is_invalid() && LEAVES.contains(&control_type) {
            return Ok(());
        }
        let children = if loaded {
            Some(elements(element.GetCachedChildren())?)
        } else if class_name(window.0 as isize) == RIBBON
            || (control_type == UIA_ListItemControlTypeId
                && element.CachedFrameworkId().is_ok_and(|id| id == DIRECT_UI))
        {
            // A failure here is not the walk's: the walker may still answer.
            element
                .BuildUpdatedCache(&self.subtree)
                .and_then(|whole| elements(whole.GetCachedChildren()))
                .ok()
        } else {
            None
        };
        if let Some(children) = children {
            children.iter().all(|child| visit(child, true));
            return Ok(());
        }
        self.visit_level(element, &self.one, |child| visit(child, false))
    }

    /// One child per provider request. A narrow cache can omit values and
    /// text patterns entirely when all the reader needs is browser chrome.
    pub(super) unsafe fn visit_level(
        &self,
        element: &IUIAutomationElement,
        cache: &IUIAutomationCacheRequest,
        visit: impl FnMut(&IUIAutomationElement) -> bool,
    ) -> Result<()> {
        visit_siblings(
            self.navigate(element, cache, |walker| {
                walker.GetFirstChildElementBuildCache
            }),
            |child| {
                self.navigate(child, cache, |walker| {
                    walker.GetNextSiblingElementBuildCache
                })
            },
            visit,
        )
    }

    /// One walker step. The generated wrappers report "no such element" as an
    /// error, which would hide a failed call.
    unsafe fn navigate(
        &self,
        element: &IUIAutomationElement,
        cache: &IUIAutomationCacheRequest,
        step: impl FnOnce(&IUIAutomationTreeWalker_Vtbl) -> Step,
    ) -> Result<Option<IUIAutomationElement>> {
        let mut raw = std::ptr::null_mut();
        step(Interface::vtable(&self.walker))(
            Interface::as_raw(&self.walker),
            Interface::as_raw(element),
            Interface::as_raw(cache),
            &mut raw,
        )
        .ok()?;
        Ok((!raw.is_null()).then(|| IUIAutomationElement::from_raw(raw)))
    }
}

type Raw = *mut std::ffi::c_void;
type Step = unsafe extern "system" fn(Raw, Raw, Raw, *mut Raw) -> HRESULT;

/// The members of a UIA result array, where a null array means none.
unsafe fn elements(array: Result<IUIAutomationElementArray>) -> Result<Vec<IUIAutomationElement>> {
    let array = match array {
        Err(error) if error.code().is_ok() => return Ok(Vec::new()),
        array => array?,
    };
    (0..array.Length()?)
        .map(|at| array.GetElement(at))
        .collect()
}

/// Join this thread to the MTA unless COM is already up on it, and pin the
/// process-wide MTA so direct `uia::*` callers stay protected when worker
/// threads retire. The init is never paired with `CoUninitialize`: retained
/// element pointers in a walk result outlive the call. `RPC_E_CHANGED_MODE`
/// means the thread is already an STA, where UIA works and the init took no
/// reference to release. Returns whether the thread is in the MTA.
fn ensure_com() -> Result<bool> {
    let in_mta = joined_mta(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) })?;
    crate::pin_mta_or_warn();
    Ok(in_mta)
}

fn joined_mta(hr: HRESULT) -> Result<bool> {
    if hr == RPC_E_CHANGED_MODE {
        return Ok(false);
    }
    hr.ok().map(|()| true)
}

/// Run `read` with this process's UIA client. Setting one up for each read
/// cost several COM activations and calls. An STA thread cannot share it and
/// gets its own.
pub(crate) fn with_client<T>(read: impl FnOnce(&Client) -> T) -> std::result::Result<T, String> {
    static SHARED: OnceLock<Client> = OnceLock::new();
    let in_mta = ensure_com().map_err(|e| format!("COM init failed: {e}"))?;
    let create = || unsafe { Client::new() }.map_err(|e| format!("UIA init failed: {e}"));
    Ok(match SHARED.get() {
        Some(client) if in_mta => read(client),
        _ => {
            let client = create()?;
            if in_mta {
                read(SHARED.get_or_init(|| client))
            } else {
                read(&client)
            }
        }
    })
}

#[cfg(test)]
#[path = "nav_tests.rs"]
mod tests;

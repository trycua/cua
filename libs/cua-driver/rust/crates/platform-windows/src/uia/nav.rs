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
use windows::core::{Interface, Result, HRESULT};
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
pub(super) const CHROMIUM: &str = "Chrome";

pub(super) struct View {
    pub(super) walker: IUIAutomationTreeWalker,
    /// Fetches one element with every property the node projection reads.
    pub(super) one: IUIAutomationCacheRequest,
}

/// UIA client objects with nothing about any window in them.
pub(crate) struct Client {
    pub(crate) automation: IUIAutomation,
    pub(super) control: View,
    chromium: View,
    /// The control view of an element and everything below it.
    subtree: IUIAutomationCacheRequest,
    /// Every property was accepted, so a walk can be complete.
    pub(super) complete: bool,
}

// SAFETY: UIA client objects are free-threaded within the MTA. `client` shares
// one only between MTA threads.
unsafe impl Send for Client {}
unsafe impl Sync for Client {}

impl Client {
    unsafe fn new() -> Result<Self> {
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        let control = automation.ControlViewCondition()?;
        let one = automation.CreateCacheRequest()?;
        one.SetTreeScope(TreeScope_Element)?;
        one.SetTreeFilter(&control)?;
        let mut complete = true;
        for &property in super::NODE_PROPERTIES
            .iter()
            .chain(super::ACTIONS.iter().map(|(property, _)| property))
        {
            complete &= one.AddProperty(property).is_ok();
        }
        // Identifies DirectUI rows and Chromium documents.
        let _ = one.AddProperty(UIA_FrameworkIdPropertyId);
        let subtree = one.Clone()?;
        subtree.SetTreeScope(TreeScope_Subtree)?;

        // Chromium omits plain scroll boxes from the control view. Testing
        // both axes in the walker slows down even pages with no such boxes.
        // Let the walker select candidates and cache each one without a
        // second filter. The projection checks the axes on candidates only.
        let scroll = automation
            .CreatePropertyCondition(UIA_IsScrollPatternAvailablePropertyId, &true.into())?;
        let chromium = automation.CreateOrCondition(&control, &scroll)?;
        let chromium_one = one.Clone()?;
        chromium_one.SetTreeFilter(&automation.RawViewCondition()?)?;
        Ok(Self {
            control: View {
                walker: automation.ControlViewWalker()?,
                one,
            },
            chromium: View {
                walker: automation.CreateTreeWalker(&chromium)?,
                one: chromium_one,
            },
            automation,
            subtree,
            complete,
        })
    }

    /// Visit `element`'s children in order until `visit` returns
    /// `false`. `loaded` says `element` was fetched with its descendants, and
    /// is passed on for each child. `Err` means a sibling could not be fetched.
    pub(super) unsafe fn visit_children(
        &self,
        element: &IUIAutomationElement,
        loaded: bool,
        in_chromium_document: bool,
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
        let view = if in_chromium_document {
            &self.chromium
        } else {
            &self.control
        };
        view.visit_level(element, &view.one, |child| visit(child, false))
    }
}

impl View {
    /// One child per provider request. A narrow cache can omit values and
    /// text patterns entirely when all the reader needs is browser chrome.
    pub(super) unsafe fn visit_level(
        &self,
        element: &IUIAutomationElement,
        cache: &IUIAutomationCacheRequest,
        visit: impl FnMut(&IUIAutomationElement) -> bool,
    ) -> Result<()> {
        visit_siblings(
            navigate(&self.walker, element, cache, |walker| {
                walker.GetFirstChildElementBuildCache
            }),
            |child| {
                navigate(&self.walker, child, cache, |walker| {
                    walker.GetNextSiblingElementBuildCache
                })
            },
            visit,
        )
    }
}

/// One walker step. The generated wrappers report "no such element" as an
/// error, which would hide a failed call.
unsafe fn navigate(
    walker: &IUIAutomationTreeWalker,
    element: &IUIAutomationElement,
    cache: &IUIAutomationCacheRequest,
    step: impl FnOnce(&IUIAutomationTreeWalker_Vtbl) -> Step,
) -> Result<Option<IUIAutomationElement>> {
    let mut raw = std::ptr::null_mut();
    step(Interface::vtable(walker))(
        Interface::as_raw(walker),
        Interface::as_raw(element),
        Interface::as_raw(cache),
        &mut raw,
    )
    .ok()?;
    Ok((!raw.is_null()).then(|| IUIAutomationElement::from_raw(raw)))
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

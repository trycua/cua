// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background-safe "scroll an off-screen element into view" for coordinate actions.
//!
//! The element cache records each actionable element's screen center at walk
//! time. On a short display (e.g. 1024x768) a tall window reflows so some
//! controls sit below the visible area; their cached center then falls outside
//! the window rect. A raw coordinate tap there lands on whatever is actually
//! at that pixel - the taskbar, another window - instead of the control. The
//! click/double-click/right-click element paths already turn that into a clean
//! error via `input::point_in_window_bounds`; this module lets them first ask
//! the control to make itself visible so the action can proceed.
//!
//! Two strategies, tried in order:
//!
//! 1. `IUIAutomationScrollItemPattern::ScrollIntoView` asks the *element* to
//!    scroll itself into view through its own scroll container (the cleanest
//!    option - the control knows how to reveal itself). Only items inside an
//!    items-control (ListItem, TreeItem, web/XAML virtualized rows) implement
//!    `ScrollItemPattern`, so this is a no-op for plain controls in a generic
//!    `ScrollViewer`.
//!
//! 2. Ancestor `IUIAutomationScrollPattern` fallback. A plain WPF/Win32 control
//!    inside a `ScrollViewer` (e.g. a `Button` in the harness's main scroll
//!    region) exposes only `InvokePattern` - NOT `ScrollItemPattern` - so step
//!    1 can't move it (verified on the WPF harness: the off-screen Increment
//!    button reports `Unsupported Pattern`). Its ancestor `ScrollViewer` *does*
//!    expose `ScrollPattern`, so we walk up to the first vertically-scrollable
//!    ancestor and `Scroll` the container until the target's live bounding rect
//!    re-enters the viewport, then re-read its center.
//!
//! Both are delivered over the UI Automation accessibility channel, not the
//! input queue, so they neither raise nor activate the window. We still wrap the
//! scroll calls in the UWP foreground-steal bypass for parity with the Invoke
//! path (XAML hosts can self-foreground on UIA-driven layout changes); the
//! bypass is a no-op for classic Win32 hosts.

use std::mem::ManuallyDrop;
use std::thread::sleep;
use std::time::Duration;

use crate::scroll_amount::{step_amounts, Amount};
use cua_driver_contract::{ScrollBy, ScrollDirection};
use windows::core::Interface;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::UI::Accessibility::{
    IUIAutomationElement, IUIAutomationScrollItemPattern, IUIAutomationScrollPattern, ScrollAmount,
    ScrollAmount_LargeDecrement, ScrollAmount_LargeIncrement, ScrollAmount_NoAmount,
    ScrollAmount_SmallDecrement, ScrollAmount_SmallIncrement, UIA_ScrollItemPatternId,
    UIA_ScrollPatternId,
};

/// View an element the caller retains. The reference stays the caller's, so the
/// view must not release it on any path out of a function, early ones included.
unsafe fn borrow(element_ptr: usize) -> ManuallyDrop<IUIAutomationElement> {
    ManuallyDrop::new(IUIAutomationElement::from_raw(element_ptr as *mut _))
}

/// Return UIA's live IsOffscreen state for a retained element pointer.
///
/// `None` means the property could not be read. Callers fail open in that case
/// so a transient UIA query never blocks an otherwise valid coordinate action.
///
/// # Safety
///
/// `element_ptr` must be zero or a live `IUIAutomationElement` pointer that the
/// caller retains for the duration of the call.
pub unsafe fn element_is_offscreen(element_ptr: usize) -> Option<bool> {
    if element_ptr == 0 {
        return None;
    }
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    let elem = borrow(element_ptr);
    elem.CurrentIsOffscreen().ok().map(|value| value.as_bool())
}

/// Ask the UIA element behind `element_ptr` to scroll itself into view, then
/// return its fresh on-screen center (from the element's *live* bounding rect,
/// since the cached center is stale once the control has moved).
///
/// Tries `ScrollItemPattern::ScrollIntoView` first; if that leaves the element
/// off-screen (unsupported, or the container ignored it) it falls back to
/// scrolling the nearest vertically-scrollable ancestor via `ScrollPattern`.
///
/// Returns `None` when neither strategy lands the element inside its host
/// window - callers fall back to the existing off-screen failure in that case.
///
/// # Safety
/// `element_ptr` must be a live `IUIAutomationElement` vtable pointer. Callers
/// hold it alive through a `RetainedElement` guard (its COM `AddRef`) for the
/// duration of this call. We borrow the pointer without consuming the cache's
/// refcount.
pub unsafe fn scroll_into_view_and_recenter(
    host_hwnd: u64,
    element_ptr: usize,
) -> Option<(i32, i32)> {
    if element_ptr == 0 {
        return None;
    }
    // Ensure COM is live on THIS thread before the first UIA call. Strategy 1
    // (`scroll_item_into_view`) touches UIA directly, so on a worker thread that
    // never called `CoInitializeEx` it would otherwise fail with
    // `CO_E_NOTINITIALIZED`. Fire-and-forget + idempotent (the crate convention,
    // see `uia::mod`): a redundant init just returns S_FALSE /
    // RPC_E_CHANGED_MODE, which the `let _ =` swallows.
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

    let elem = borrow(element_ptr);

    // A recentred point only counts if it actually lands inside the host window
    // - otherwise the coordinate tap would still miss. This mirrors the caller's
    // own bounds check so an ineffective ScrollIntoView falls through to the
    // ancestor ScrollPattern fallback instead of returning a bogus center.
    let actionable = |c: (i32, i32)| -> Option<(i32, i32)> {
        let visible = elem
            .CurrentIsOffscreen()
            .map(|value| !value.as_bool())
            .unwrap_or(true);
        if visible && crate::input::point_in_window_bounds(host_hwnd, c.0, c.1) {
            Some(c)
        } else {
            None
        }
    };

    scroll_item_into_view(host_hwnd, &elem)
        .and_then(actionable)
        .or_else(|| scroll_ancestors_into_view(host_hwnd, &elem).and_then(actionable))
}

pub(super) fn can_scroll(element: &IUIAutomationElement) -> bool {
    unsafe {
        element
            .GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId)
            .is_ok_and(|pattern| {
                pattern
                    .CurrentVerticallyScrollable()
                    .is_ok_and(|v| v.as_bool())
                    || pattern
                        .CurrentHorizontallyScrollable()
                        .is_ok_and(|h| h.as_bool())
            })
    }
}

fn native_amount(amount: Amount) -> ScrollAmount {
    match amount {
        Amount::LargeDecrement => ScrollAmount_LargeDecrement,
        Amount::SmallDecrement => ScrollAmount_SmallDecrement,
        Amount::None => ScrollAmount_NoAmount,
        Amount::LargeIncrement => ScrollAmount_LargeIncrement,
        Amount::SmallIncrement => ScrollAmount_SmallIncrement,
    }
}

/// Scroll a cached UIA scroll container by `amount` lines or pages in the
/// requested direction.
///
/// WebView2/Tauri content can expose a real `ScrollPattern` even though its
/// top-level host HWND ignores `WM_VSCROLL`. Keeping this on the UIA channel
/// makes indexed background scrolls reach that container without activating
/// the host window.
///
/// # Safety
///
/// `element_ptr` must be a live `IUIAutomationElement` pointer that the caller
/// retains for the duration of the call.
///
/// `shield_hwnd` is the host top level to run the `Scroll` calls under the
/// foreground-steal shield (`fg_bypass::run_with_uwp_bypass`), or `0` for none.
/// A Chromium/Electron `ScrollPattern.Scroll` reaches the browser's focus path
/// and self-activates the host exactly like `InvokePattern.Invoke`; the shield
/// is what keeps that from moving the user's foreground window. The shield also
/// covers `settle`, because the renderer handles the scroll on a later turn.
pub unsafe fn scroll_element(
    element_ptr: usize,
    direction: ScrollDirection,
    by: ScrollBy,
    amount: u32,
    shield_hwnd: isize,
    settle: Duration,
) -> anyhow::Result<()> {
    if element_ptr == 0 {
        anyhow::bail!("cached UIA scroll element is null");
    }
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    let elem = borrow(element_ptr);
    let pattern = elem
        .GetCurrentPattern(UIA_ScrollPatternId)
        .map_err(|e| anyhow::anyhow!("UIA ScrollPattern unavailable: {e}"))?;
    let scroll = pattern
        .cast::<IUIAutomationScrollPattern>()
        .map_err(|e| anyhow::anyhow!("UIA ScrollPattern cast failed: {e}"))?;
    let (horizontal, vertical) = step_amounts(direction, by);
    let (horizontal, vertical) = (native_amount(horizontal), native_amount(vertical));
    crate::uia::fg_bypass::run_with_uwp_bypass(shield_hwnd, || {
        for _ in 0..amount.max(1) {
            scroll
                .Scroll(horizontal, vertical)
                .map_err(|e| anyhow::anyhow!("UIA scroll failed: {e}"))?;
        }
        // Keep the shield up while the host handles the queued scroll.
        sleep(settle);
        Ok(())
    })
}

/// Strategy 1: `ScrollItemPattern::ScrollIntoView` on the element itself.
unsafe fn scroll_item_into_view(host_hwnd: u64, elem: &IUIAutomationElement) -> Option<(i32, i32)> {
    let pattern = elem.GetCurrentPattern(UIA_ScrollItemPatternId).ok()?;
    let scroll_item = pattern.cast::<IUIAutomationScrollItemPattern>().ok()?;
    // Drive the scroll inside the UWP foreground-steal bypass (no-op for
    // non-XAML hosts) so a XAML host can't self-raise on the layout change.
    crate::uia::fg_bypass::run_with_uwp_bypass(host_hwnd as isize, || scroll_item.ScrollIntoView())
        .ok()?;
    let rect = elem.CurrentBoundingRectangle().ok()?;
    Some(((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2))
}

/// Strategy 2: walk every vertically-scrollable ancestor and use
/// `ScrollPattern::Scroll` until the target's live rect re-enters a visible
/// viewport.
unsafe fn scroll_ancestors_into_view(
    host_hwnd: u64,
    elem: &IUIAutomationElement,
) -> Option<(i32, i32)> {
    let walker = super::nav::with_client(|client| client.control.walker.clone()).ok()?;

    // Collect every vertically-scrollable ancestor. Nested controls are common:
    // a ListItem may already be visible inside its ListBox while that entire
    // ListBox is clipped by an outer page ScrollViewer. Trying only the nearest
    // pattern leaves the element hidden even though another ancestor can reveal it.
    let mut containers: Vec<(IUIAutomationElement, IUIAutomationScrollPattern)> = Vec::new();
    let mut cur = walker.GetParentElement(elem).ok()?;
    for _ in 0..16 {
        if let Ok(p) = cur.GetCurrentPattern(UIA_ScrollPatternId) {
            if let Ok(sp) = p.cast::<IUIAutomationScrollPattern>() {
                let scrollable = sp
                    .CurrentVerticallyScrollable()
                    .map(|b| b.as_bool())
                    .unwrap_or(false);
                if scrollable {
                    containers.push((cur.clone(), sp));
                }
            }
        }
        match walker.GetParentElement(&cur) {
            Ok(parent) => cur = parent,
            Err(_) => break,
        }
    }

    for (container, sp) in containers {
        let crect = container.CurrentBoundingRectangle().ok()?;
        // Iteratively scroll this container until the target's center sits inside
        // its viewport. If UIA still marks the target off-screen, continue with
        // the next outer scrollable ancestor.
        let mut last_dir = 0i32;
        for _ in 0..60 {
            let tr = elem.CurrentBoundingRectangle().ok()?;
            let tcy = (tr.top + tr.bottom) / 2;
            if tcy >= crect.top && tcy <= crect.bottom {
                break;
            }
            let dir = if tcy < crect.top { -1 } else { 1 };
            let overshot = last_dir != 0 && dir != last_dir;
            let amount = match (dir, overshot) {
                (-1, false) => ScrollAmount_LargeDecrement,
                (-1, true) => ScrollAmount_SmallDecrement,
                (_, false) => ScrollAmount_LargeIncrement,
                (_, true) => ScrollAmount_SmallIncrement,
            };
            let scrolled = crate::uia::fg_bypass::run_with_uwp_bypass(host_hwnd as isize, || {
                sp.Scroll(ScrollAmount_NoAmount, amount)
            });
            if scrolled.is_err() {
                break;
            }
            last_dir = dir;
            sleep(Duration::from_millis(15));
        }
        let rect = elem.CurrentBoundingRectangle().ok()?;
        let center = ((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2);
        let visible = elem
            .CurrentIsOffscreen()
            .map(|value| !value.as_bool())
            .unwrap_or(true);
        if visible && crate::input::point_in_window_bounds(host_hwnd, center.0, center.1) {
            return Some(center);
        }
    }

    let rect = elem.CurrentBoundingRectangle().ok()?;
    Some(((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2))
}

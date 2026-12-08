// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which window's accessibility tree holds an app's own popup window.
//!
//! macOS lists a popup an app draws in its own borderless window (Chrome's
//! tab context menu, for one) as a separate CGWindowID, while the app's AX
//! hierarchy puts the popup's `AXMenu` under the `AXWindow` that opened it.
//! No `AXWindow` reports the popup's id, so a snapshot of that id is
//! unresolved (issue #7672). This module finds the window whose tree holds the
//! popup from native AX and CGWindowList facts alone: hit-test the app at the
//! popup's center, climb `AXParent` through the elements that fit the
//! popup's frame, require a popup-role element (`AXMenu`, `AXPopover`) among
//! them that fills the popup, and name the `AXWindow` above them.
//!
//! The answer is advisory, so the probe is bounded by [`PROBE_BUDGET`] and a
//! slow app yields no host rather than a slow response.

use std::time::{Duration, Instant};

use core_foundation::base::{CFRelease, CFTypeRef};

use super::bindings::{
    ax_get_window_id, copy_element_attr, copy_string_attr, element_screen_rect,
    AXUIElementCopyElementAtPosition, AXUIElementCreateApplication, AXUIElementRef,
    AXUIElementSetMessagingTimeout,
};
use crate::windows::WindowBounds;

/// Bounded `AXParent` ascent from the hit element.
const MAX_ANCESTORS: usize = 40;

/// Per-call AX messaging timeout, in seconds.
const AX_TIMEOUT_S: f32 = 0.1;

/// Wall-clock budget for the whole probe. The AX walk stops climbing once it
/// is spent, and [`popup_host_window_bounded`] stops waiting shortly after.
pub(crate) const PROBE_BUDGET: Duration = Duration::from_millis(300);

/// Standard AX roles of a popup's root. Evidence that the hit is the popup
/// itself, not a control of a window behind an AX-invisible popup.
const POPUP_ROLES: &[&str] = &["AXMenu", "AXPopover"];

/// Points an element's frame may stick out past the popup window's bounds
/// and still count as drawn inside it (rounding of backing-scale frames).
const EDGE_SLACK: f64 = 2.0;

/// Share of the popup window's area the popup's root element must cover, so a
/// small control of the window behind is never taken for the popup.
const MIN_COVER: f64 = 0.5;

/// One element on the hit element's `AXParent` chain.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AncestorFacts {
    pub(crate) role: Option<String>,
    /// `[x, y, width, height]` in screen points.
    pub(crate) frame: Option<[f64; 4]>,
    /// `_AXUIElementGetWindow`, read for `AXWindow` elements only.
    pub(crate) window_id: Option<u32>,
}

fn fits_inside(frame: &[f64; 4], bounds: &WindowBounds) -> bool {
    let [x, y, w, h] = *frame;
    w > 0.0
        && h > 0.0
        && x >= bounds.x - EDGE_SLACK
        && y >= bounds.y - EDGE_SLACK
        && x + w <= bounds.x + bounds.width + EDGE_SLACK
        && y + h <= bounds.y + bounds.height + EDGE_SLACK
}

/// The window id whose tree holds the popup, given the hit element's ancestor
/// chain (hit first). Pure.
///
/// Climbing from the hit, the elements whose frames fit the popup window are
/// the popup's own. One of them must have a popup role ([`POPUP_ROLES`]) and
/// cover at least [`MIN_COVER`] of the window; without that evidence the hit
/// may be a control of a window behind the popup, and nothing is named. The
/// host is the first `AXWindow` above them, and it must report a CGWindowID
/// other than the popup's. Anything else is `None`.
pub(crate) fn host_from_ancestry(
    chain: &[AncestorFacts],
    popup_window_id: u32,
    popup_bounds: &WindowBounds,
) -> Option<u32> {
    let popup_area = popup_bounds.width * popup_bounds.height;
    if popup_area <= 0.0 {
        return None;
    }
    let inside = chain
        .iter()
        .take_while(|element| {
            element.role.as_deref() != Some("AXWindow")
                && element
                    .frame
                    .as_ref()
                    .is_some_and(|frame| fits_inside(frame, popup_bounds))
        })
        .count();
    let is_popup = chain[..inside].iter().any(|element| {
        let [_, _, w, h] = element.frame.unwrap_or_default();
        element
            .role
            .as_deref()
            .is_some_and(|role| POPUP_ROLES.contains(&role))
            && w * h >= MIN_COVER * popup_area
    });
    if !is_popup {
        return None;
    }
    let host = chain[inside..]
        .iter()
        .find(|element| element.role.as_deref() == Some("AXWindow"))?;
    host.window_id.filter(|&id| id != popup_window_id)
}

/// The window of `pid` whose accessibility tree holds the popup drawn in
/// `popup_window_id`, when the popup's own id resolves to no `AXWindow`.
///
/// Reads AX and WindowServer; call off the async runtime. `None` when the
/// popup or the host is not on screen, the hit-test misses the popup, the
/// probe runs out of [`PROBE_BUDGET`], or no other window of the same pid
/// claims it.
pub(crate) fn popup_host_window(pid: i32, popup_window_id: u32) -> Option<u32> {
    let deadline = Instant::now() + PROBE_BUDGET;
    let popup = crate::windows::describe_window(popup_window_id)?;
    if popup.pid != pid || !popup.is_on_screen {
        return None;
    }
    let bounds = popup.bounds;
    let chain = unsafe {
        ancestor_chain(
            pid,
            bounds.x + bounds.width / 2.0,
            bounds.y + bounds.height / 2.0,
            deadline,
        )
    };
    let host = host_from_ancestry(&chain, popup_window_id, &bounds)?;
    let window = crate::windows::describe_window(host)?;
    (window.pid == pid && window.is_on_screen).then_some(host)
}

/// [`popup_host_window`] from async code: off the runtime, and given up on
/// (as no host) once [`PROBE_BUDGET`] and a short grace have passed.
pub(crate) async fn popup_host_window_bounded(pid: i32, popup_window_id: u32) -> Option<u32> {
    let probe = tokio::task::spawn_blocking(move || popup_host_window(pid, popup_window_id));
    tokio::time::timeout(PROBE_BUDGET + Duration::from_millis(100), probe)
        .await
        .ok()?
        .ok()
        .flatten()
}

/// Facts for the element `pid` reports at a screen point and its ancestors,
/// read until an `AXWindow`, the top, or `deadline`.
unsafe fn ancestor_chain(pid: i32, x: f64, y: f64, deadline: Instant) -> Vec<AncestorFacts> {
    let app = AXUIElementCreateApplication(pid);
    if app.is_null() {
        return Vec::new();
    }
    AXUIElementSetMessagingTimeout(app, AX_TIMEOUT_S);
    let mut hit: AXUIElementRef = std::ptr::null_mut();
    let err = AXUIElementCopyElementAtPosition(app, x as f32, y as f32, &mut hit);
    CFRelease(app as CFTypeRef);
    if err != 0 || hit.is_null() {
        return Vec::new();
    }
    let mut chain = Vec::new();
    let mut current = hit;
    for _ in 0..MAX_ANCESTORS {
        if Instant::now() >= deadline {
            break;
        }
        AXUIElementSetMessagingTimeout(current, AX_TIMEOUT_S);
        let role = copy_string_attr(current, "AXRole");
        let window_id = if role.as_deref() == Some("AXWindow") {
            ax_get_window_id(current)
        } else {
            None
        };
        let is_window = role.as_deref() == Some("AXWindow");
        chain.push(AncestorFacts {
            role,
            frame: element_screen_rect(current),
            window_id,
        });
        let parent = if is_window {
            None
        } else {
            copy_element_attr(current, "AXParent")
        };
        CFRelease(current as CFTypeRef);
        match parent {
            Some(parent) => current = parent,
            None => return chain,
        }
    }
    CFRelease(current as CFTypeRef);
    chain
}

#[cfg(test)]
mod tests {
    use super::*;

    const POPUP: u32 = 501;
    const MAIN: u32 = 77;

    fn bounds() -> WindowBounds {
        WindowBounds {
            x: 300.0,
            y: 200.0,
            width: 240.0,
            height: 400.0,
        }
    }

    fn element(role: &str, frame: [f64; 4]) -> AncestorFacts {
        AncestorFacts {
            role: Some(role.into()),
            frame: Some(frame),
            window_id: None,
        }
    }

    fn window(id: Option<u32>) -> AncestorFacts {
        AncestorFacts {
            role: Some("AXWindow".into()),
            frame: Some([0.0, 0.0, 1440.0, 900.0]),
            window_id: id,
        }
    }

    /// The Chrome tab context menu shape from #7672: the menu item under the
    /// popup's center climbs to an `AXMenu` that fills the popup window, and
    /// that menu sits under the main `AXWindow`.
    fn menu_chain() -> Vec<AncestorFacts> {
        vec![
            element("AXMenuItem", [304.0, 380.0, 232.0, 22.0]),
            element("AXMenu", [300.0, 200.0, 240.0, 400.0]),
            element("AXGroup", [0.0, 80.0, 1440.0, 820.0]),
            window(Some(MAIN)),
        ]
    }

    #[test]
    fn a_menu_under_the_main_window_names_the_main_window() {
        assert_eq!(
            host_from_ancestry(&menu_chain(), POPUP, &bounds()),
            Some(MAIN)
        );
    }

    #[test]
    fn a_frame_rounded_past_the_popup_edge_still_fits() {
        let mut chain = menu_chain();
        chain[1].frame = Some([299.0, 199.5, 241.5, 401.0]);
        assert_eq!(host_from_ancestry(&chain, POPUP, &bounds()), Some(MAIN));
    }

    /// A hit on a small control of the window behind the popup is not the
    /// popup: nothing on its chain covers the popup window.
    #[test]
    fn a_small_element_of_the_window_behind_is_not_the_popup() {
        let chain = vec![
            element("AXButton", [400.0, 390.0, 30.0, 20.0]),
            element("AXToolbar", [0.0, 380.0, 1440.0, 40.0]),
            window(Some(MAIN)),
        ];
        assert_eq!(host_from_ancestry(&chain, POPUP, &bounds()), None);
    }

    /// The verifier's counterexample: an AX-invisible popup over a sibling
    /// window, where the hit is an ordinary control of that sibling whose
    /// frame happens to fill the popup. No popup role, so no host.
    #[test]
    fn a_control_that_fills_the_popup_without_a_popup_role_is_not_the_popup() {
        let chain = vec![
            element("AXGroup", [300.0, 200.0, 240.0, 400.0]),
            element("AXSplitGroup", [0.0, 80.0, 1440.0, 820.0]),
            window(Some(MAIN)),
        ];
        assert_eq!(host_from_ancestry(&chain, POPUP, &bounds()), None);
    }

    /// A popup role on a small element (a menu button of the window behind)
    /// is not evidence: it must fill the popup.
    #[test]
    fn a_small_menu_is_not_the_popup() {
        let chain = vec![
            element("AXMenu", [400.0, 390.0, 60.0, 40.0]),
            element("AXGroup", [0.0, 80.0, 1440.0, 820.0]),
            window(Some(MAIN)),
        ];
        assert_eq!(host_from_ancestry(&chain, POPUP, &bounds()), None);
    }

    /// A wrapper with the popup's frame above the `AXMenu` is still the popup.
    #[test]
    fn a_wrapper_around_the_menu_still_names_the_host() {
        let mut chain = menu_chain();
        chain.insert(2, element("AXGroup", [300.0, 200.0, 240.0, 400.0]));
        assert_eq!(host_from_ancestry(&chain, POPUP, &bounds()), Some(MAIN));
    }

    /// A probe that ran out of budget before reaching an `AXWindow` names
    /// nothing.
    #[test]
    fn a_chain_cut_before_the_window_names_nothing() {
        let mut chain = menu_chain();
        chain.truncate(3);
        assert_eq!(host_from_ancestry(&chain, POPUP, &bounds()), None);
    }

    #[test]
    fn the_popup_itself_is_never_its_own_host() {
        let mut chain = menu_chain();
        chain[3] = window(Some(POPUP));
        assert_eq!(host_from_ancestry(&chain, POPUP, &bounds()), None);
    }

    #[test]
    fn a_window_without_an_id_names_nothing() {
        let mut chain = menu_chain();
        chain[3] = window(None);
        assert_eq!(host_from_ancestry(&chain, POPUP, &bounds()), None);
    }

    #[test]
    fn a_menu_parented_to_the_application_names_nothing() {
        let mut chain = menu_chain();
        chain.truncate(2);
        chain.push(element("AXApplication", [0.0, 0.0, 0.0, 0.0]));
        assert_eq!(host_from_ancestry(&chain, POPUP, &bounds()), None);
    }

    #[test]
    fn a_hit_without_a_frame_names_nothing() {
        let mut chain = menu_chain();
        chain[0].frame = None;
        assert_eq!(host_from_ancestry(&chain, POPUP, &bounds()), None);
    }

    #[test]
    fn an_empty_chain_or_popup_names_nothing() {
        assert_eq!(host_from_ancestry(&[], POPUP, &bounds()), None);
        let empty = WindowBounds {
            width: 0.0,
            ..bounds()
        };
        assert_eq!(host_from_ancestry(&menu_chain(), POPUP, &empty), None);
    }
}

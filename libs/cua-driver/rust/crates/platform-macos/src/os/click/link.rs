// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A link that offers no AXPress is clicked at its centre, where it is visible
//! right before the click.

use crate::{
    ax::bindings::{ancestry, copy_string_attr, AXUIElementRef},
    ax::snapshot::RetainedElement,
    input::mouse::Aim,
};
use cua_driver_core::os_backend::{Refusal, RefusalCode};

/// The link that a pixel click was resolved from.
#[derive(Clone)]
pub(super) struct PixelElementOrigin {
    pub(super) element: RetainedElement,
    pub(super) role: String,
    pub(super) title: String,
    pub(super) label: String,
}

/// Whether a click on a link goes to its centre instead. Inline SwiftUI links offer no AXPress and
/// fail one with -25200. An unread action list keeps the AX path.
pub(super) fn should_route_link_click_to_pixel(
    action: &str,
    button: &str,
    role: &str,
    advertised: &[String],
    actions_confirmed: bool,
) -> bool {
    button == "left"
        && role == "AXLink"
        && actions_confirmed
        && crate::input::ax_actions::map_action(action).ok() == Some("AXPress")
        && !advertised.iter().any(|name| name == "AXPress")
}

/// The window a click at an element's centre goes to: the sheet that holds the element, when the
/// snapshot was of its parent.
pub(super) fn pixel_target_window_id(
    requested_wid: u32,
    element_window: Option<crate::ax::exact_target::AxWindowId>,
) -> u32 {
    element_window
        .filter(|window| window.own != 0 && window.is(requested_wid))
        .map_or(requested_wid, |window| window.own)
}

/// Whether `[x, y, width, height]` is a real rectangle that holds `point`.
pub(in crate::os) fn holds([x, y, width, height]: [f64; 4], (px, py): (f64, f64)) -> bool {
    let within = |start: f64, size: f64, at: f64| {
        [start, size, at].iter().all(|value| value.is_finite())
            && size > 0.0
            && (start..start + size).contains(&at)
    };
    within(x, width, px) && within(y, height, py)
}

/// The first scroll area or web area among `ancestors` whose frame does not hold `point`.
pub(super) fn find_clipping_viewport<E>(
    ancestors: impl Iterator<Item = E>,
    point: (f64, f64),
    role: impl Fn(&E) -> Option<String>,
    rect: impl Fn(&E) -> Option<[f64; 4]>,
) -> Option<(String, [f64; 4])> {
    const MAX_ANCESTORS: usize = 40;
    for current in ancestors.take(MAX_ANCESTORS) {
        let role = role(&current)?;
        match role.as_str() {
            "AXWindow" | "AXSheet" | "AXApplication" => break,
            "AXScrollArea" | "AXWebArea" => {
                if let Some(viewport) = rect(&current).filter(|rect| !holds(*rect, point)) {
                    return Some((role, viewport));
                }
            }
            _ => {}
        }
    }
    None
}

fn hidden(detail: String) -> Refusal {
    Refusal::new(RefusalCode::ElementNotVisible, detail)
}

pub(super) fn resolve_link_point_with(
    label: &str,
    window_id: u32,
    center: Option<(f64, f64)>,
    bounds: Option<crate::windows::WindowBounds>,
    clipping_viewport: impl FnOnce((f64, f64)) -> Option<(String, [f64; 4])>,
) -> Result<Aim, Refusal> {
    let Some(center) = center.filter(|(x, y)| x.is_finite() && y.is_finite()) else {
        return Err(hidden(format!("{label} has no on-screen centre to click")));
    };
    let bounds = bounds.ok_or_else(|| crate::windows::gone(window_id))?;
    let window = [bounds.x, bounds.y, bounds.width, bounds.height];
    if !holds(window, (bounds.x, bounds.y)) {
        return Err(crate::windows::gone(window_id));
    }
    let outside = |owner: String, area: &str, [x, y, width, height]: [f64; 4]| {
        let (local_x, local_y) = (center.0 - x, center.1 - y);
        Err(hidden(format!(
            "the centre ({local_x:.1}, {local_y:.1}) pt of {label} lies outside {owner}'s \
             {width:.0}×{height:.0} pt {area}"
        )))
    };
    if !holds(window, center) {
        return outside(format!("window {window_id}"), "frame", window);
    }
    if let Some((role, viewport)) = clipping_viewport(center) {
        return outside(format!("enclosing {role}"), "viewport", viewport);
    }
    Ok(Aim::over(window_id, center, &bounds))
}

pub(super) unsafe fn resolve_live_link_point(
    element: AXUIElementRef,
    label: &str,
    window_id: u32,
    center: Option<(f64, f64)>,
) -> Result<Aim, Refusal> {
    let bounds = crate::windows::window_bounds_by_id(window_id);
    resolve_link_point_with(label, window_id, center, bounds, |point| {
        find_clipping_viewport(
            ancestry(element, usize::MAX).skip(1),
            point,
            |node| copy_string_attr(**node, "AXRole"),
            |node| crate::ax::bindings::element_screen_rect(**node),
        )
    })
}

pub(super) fn link_label(
    idx: usize,
    role: &str,
    title: Option<&str>,
    description: Option<&str>,
) -> String {
    let display = title
        .filter(|text| !text.is_empty())
        .or_else(|| description.filter(|text| !text.is_empty()))
        .unwrap_or_default();
    if display.is_empty() {
        format!("[{idx}] {role}")
    } else {
        format!("[{idx}] {role} \"{display}\"")
    }
}

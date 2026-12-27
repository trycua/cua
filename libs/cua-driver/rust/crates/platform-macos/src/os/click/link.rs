// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A link that offers no AXPress is clicked at its centre, where it is visible
//! right before the click.

use crate::{
    ax::bindings::{ancestry, copy_string_attr, AXUIElementRef},
    ax::snapshot::RetainedElement,
    input::mouse::Aim,
    os::px_frame,
};
use cua_driver_core::os_backend::{Refusal, ShotFault};

/// The link that a pixel click was resolved from.
pub(super) struct PixelElementOrigin {
    pub(super) element: RetainedElement,
    pub(super) role: String,
    pub(super) title: String,
    pub(super) label: String,
}

/// Whether a token click targets an `AXLink` whose action list is confirmed and
/// omits `AXPress`, so it should delegate to the coordinate-click path at the
/// link's center. Inline SwiftUI links expose no AX actions and fail `AXPress`
/// with `-25200` (`kAXErrorFailure`), while a real click at the link's center
/// opens them. Links that advertise `AXPress` stay on the semantic AX path, and
/// unreadable action reads fail closed.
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

/// The window id to stamp and focus for a coordinate click at an element's
/// center. When a snapshot of a parent window indexed a control inside an
/// attached sheet, `element_window.own` is the sheet's own `CGWindowID` and
/// `is(requested_wid)` holds; targeting `own` computes sheet-local coordinates
/// and routes events to the sheet rather than the parent window behind it.
pub(super) fn pixel_target_window_id(
    requested_wid: u32,
    element_window: Option<crate::ax::exact_target::AxWindowId>,
) -> u32 {
    element_window
        .filter(|window| window.own != 0 && window.is(requested_wid))
        .map_or(requested_wid, |window| window.own)
}

/// Why the centre of a link that takes no AXPress cannot be clicked now.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum LinkPointRefusal {
    WindowNotFound {
        window_id: u32,
    },
    /// The centre is unknown or not visible. Says where it is and what to do.
    NotVisible(String),
}

impl std::fmt::Display for LinkPointRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WindowNotFound { window_id } => {
                write!(
                    f,
                    "click: window {window_id} has no live frame to click in."
                )
            }
            Self::NotVisible(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for LinkPointRefusal {}

impl LinkPointRefusal {
    pub(super) fn refusal(&self) -> Refusal {
        match *self {
            Self::WindowNotFound { window_id } => px_frame::refusal(window_id, ShotFault::Gone),
            Self::NotVisible(_) => Refusal::failed(self.to_string()),
        }
    }
}

/// Whether `[x, y, width, height]` is a real rectangle that holds `point`.
pub(super) fn holds([x, y, width, height]: [f64; 4], (px, py): (f64, f64)) -> bool {
    let within = |start: f64, size: f64, at: f64| {
        [start, size, at].iter().all(|value| value.is_finite())
            && size > 0.0
            && (start..start + size).contains(&at)
    };
    within(x, width, px) && within(y, height, py)
}

/// The first `AXScrollArea` or `AXWebArea` among `ancestors`, up to their
/// window, sheet or application, with a frame that does not hold `point`, and
/// that frame.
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

pub(super) fn resolve_link_point_with(
    label: &str,
    window_id: u32,
    center: Option<(f64, f64)>,
    bounds: Option<crate::windows::WindowBounds>,
    clipping_viewport: impl FnOnce((f64, f64)) -> Option<(String, [f64; 4])>,
) -> Result<Aim, LinkPointRefusal> {
    let Some(center) = center.filter(|(x, y)| x.is_finite() && y.is_finite()) else {
        return Err(LinkPointRefusal::NotVisible(format!(
            "click: {label} advertises no AXPress and has no resolvable on-screen center for a \
             coordinate click. Scroll it into view or pass x, y from a fresh get_window_state \
             screenshot."
        )));
    };
    let bounds = bounds.ok_or(LinkPointRefusal::WindowNotFound { window_id })?;
    let window = [bounds.x, bounds.y, bounds.width, bounds.height];
    if !holds(window, (bounds.x, bounds.y)) {
        return Err(LinkPointRefusal::WindowNotFound { window_id });
    }
    let outside = |owner: String, area: &str, [x, y, width, height]: [f64; 4]| {
        let (local_x, local_y) = (center.0 - x, center.1 - y);
        Err(LinkPointRefusal::NotVisible(format!(
            "click: {label} center ({local_x:.1}, {local_y:.1}) pt lies outside {owner}'s \
             {width:.0}×{height:.0} pt {area}; coordinate click refused. Scroll it into view or \
             re-snapshot with get_window_state."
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
) -> Result<Aim, LinkPointRefusal> {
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

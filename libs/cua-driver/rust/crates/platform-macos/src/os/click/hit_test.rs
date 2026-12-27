// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A background pixel click presses the element at its point through
//! accessibility when that element takes a press.

use super::element::{ax_click_outcome, in_web_area, watches_page_after_press, NoopSuspicion};
use crate::{
    ax::{
        bindings::{
            copy_string_attr, element_at_screen_position, kAXErrorSuccess, perform_action, Ax,
        },
        exact_target::{sheet_target, SheetTarget},
    },
    os::{guarded::run_guarded, menu},
    window_change_detector::Changes,
    windows::ActionWindowSnapshot,
};
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery},
    desktop_state::spawn_blocking,
    os_backend::{DeliveryOutcome, Refusal},
};
use std::time::Instant;

/// The element of `window_id` at a screen point. The pid-scoped hit-test can
/// resolve an element from a same-process sibling that overlaps the point, so
/// one without proven ancestry in the window does not count.
pub(super) fn element_at(pid: i32, window_id: u32, (x, y): (f64, f64)) -> Option<Ax> {
    unsafe {
        element_at_screen_position(pid, x, y).filter(|element| {
            crate::ax::exact_target::element_window_id(**element)
                .is_some_and(|window| window.is(window_id))
        })
    }
}

/// Refuse a background pixel click that opens a popup's menu or a context menu
/// and so raises its window (see [`super::element::ElementClick::admit`]). Returns the element
/// read at the point, or `None` when it must be read again.
pub(super) async fn refuse_menu_at(
    snapshot: &mut ActionWindowSnapshot,
    pid: i32,
    wid: u32,
    point: (f64, f64),
    context: bool,
) -> Result<Option<Option<Ax>>, Refusal> {
    snapshot.invalidate_on_screen_if_epoch_changed();
    let mut windows = std::mem::take(snapshot.on_screen_mut());
    let read = spawn_blocking(move || {
        let mut waited = false;
        let hit = element_at(pid, wid, point);
        let refusal = hit.as_ref().and_then(|element| {
            let role = unsafe { copy_string_attr(**element, "AXRole") }.unwrap_or_default();
            menu::raise::background_menu_refusal(
                (pid, wid),
                None,
                **element,
                &role,
                context,
                &mut windows,
                &mut waited,
            )
        });
        (refusal, hit, windows, waited)
    })
    .await;
    match read {
        Ok((Some(refusal), ..)) => Err(refusal),
        Ok((None, hit, windows, false)) => {
            *snapshot.on_screen_mut() = windows;
            Ok(Some(hit))
        }
        Ok(_) | Err(_) => {
            snapshot.invalidate_after_mutation();
            Ok(None)
        }
    }
}

/// An AX press of the element under a pixel click that did not land. It may have
/// moved the focus from `prior_front`.
pub(super) struct FailedPress {
    pub(super) prior_front: Option<i32>,
    pub(super) error: String,
}

/// Press (or focus) the element under a background pixel click through AX, when
/// it takes one. `under_point` is the element there, when already read.
/// `Err(None)`: nothing at the point takes a press, and nothing was sent.
pub(super) async fn press_under_point(
    snapshot: &mut ActionWindowSnapshot,
    pid: i32,
    wid: u32,
    point: (f64, f64),
    focus_only: bool,
    under_point: Option<Option<Ax>>,
) -> Result<DeliveryOutcome, Option<FailedPress>> {
    let resolved = spawn_blocking(move || {
        let element = under_point.unwrap_or_else(|| element_at(pid, wid, point))?;
        resolve_hit_test_target(element, focus_only)
    })
    .await;
    // The read is strictly read-only: a miss keeps the snapshot.
    let Ok(Some(target)) = resolved else {
        return Err(None);
    };
    // An AXPress or AXFocused write can make a background app self-activate or
    // open a window, so it is guarded and watched like a token press.
    let prior_front = snapshot.prior_front();
    let watch_page = watches_page_after_press();
    let (pressed, changes) = run_guarded(
        Some(pid),
        prior_front,
        "click.px_hit_test",
        snapshot.on_screen_mut(),
        move || {
            Ok(dispatch_hit_test_target(
                pid, target, focus_only, watch_page,
            ))
        },
    )
    .await;
    // The attempt may have changed windows or focus.
    snapshot.invalidate_after_mutation();
    let error = match pressed {
        Ok(Some(press)) => return Ok(hit_test_press(press, focus_only, &changes)),
        Ok(None) => "the element did not take the accessibility action".to_owned(),
        Err(error) => error.to_string(),
    };
    Err(Some(FailedPress { prior_front, error }))
}

/// Actionable AX target resolved by the read-only background PX hit-test probe.
pub(super) enum HitTestTarget {
    /// An item of an open web popup pressed via AX instead of a routed pixel
    /// click (#7696).
    WebPopupItem { item: Ax, role: String },
    /// A native element that accepts `AXPress` (or `AXFocused` when
    /// `focus_only` is set).
    Element(Ax),
}

/// What a background PX click presses on `hit`, the element at its point, or
/// `None` when the routed pixel click takes over. Reads only.
pub(super) fn resolve_hit_test_target(hit: Ax, focus_only: bool) -> Option<HitTestTarget> {
    let element = *hit;
    // An item of an open web popup takes an AXPress: the
    // routed click would close the popup first (#7696).
    let web_path = (!focus_only)
        .then(|| unsafe { crate::ax::web_popup::WebPath::read(element) })
        .flatten();
    if let Some((item, role)) = web_path.as_ref().and_then(|path| path.popup_item()) {
        return Some(HitTestTarget::WebPopupItem {
            item: item.clone(),
            role: role.to_owned(),
        });
    }
    hit_test_acts_on(
        focus_only,
        || web_path.is_some() || unsafe { in_web_area(element) },
        || unsafe { crate::ax::bindings::copy_action_names(element) },
    )
    .then_some(HitTestTarget::Element(hit))
}

/// Whether the background pixel hit-test acts on the element under the point
/// itself instead of falling through to the routed pixel click. An element
/// that does not advertise AXPress can still accept it as a no-op: an Excel
/// toolbar group, a Finder list cell or a LibreOffice Calc cell returns
/// success and nothing changes, which used to come back as a pressed click
/// (#7086, #4864). Web content (`in_web_content`: the element is or sits
/// inside an `AXWebArea`) is never pressed, advertised or not: an `AXPress`
/// drops the coordinates, so a canvas, a caret placement or a pointer handler
/// never sees the click (#5484). The routed pixel click reaches what is drawn
/// there, or refuses on a toolkit that cannot take it. The one exception, an
/// item of an open web popup, is pressed before this check
/// ([`crate::ax::web_popup`], #7696).
pub(super) fn hit_test_acts_on(
    focus_only: bool,
    in_web_content: impl FnOnce() -> bool,
    advertised: impl FnOnce() -> Vec<String>,
) -> bool {
    focus_only || (!in_web_content() && advertised().iter().any(|action| action == "AXPress"))
}

/// Dispatch the AX mutation for a resolved background PX hit-test target.
/// `None` when the element did not take it.
pub(super) fn dispatch_hit_test_target(
    pid: i32,
    target: HitTestTarget,
    focus_only: bool,
    watch_page: bool,
) -> Option<HitTestPress> {
    match target {
        HitTestTarget::WebPopupItem { item, role } => {
            let page = match watch_page.then(|| sheet_target(&item)).flatten() {
                Some(SheetTarget::Clear(host)) => host.web_window.and_then(|window| {
                    crate::ax::web_effect::PageProbe::before_press(pid, &role, window)
                }),
                _ => None,
            };
            let pressed_at = Instant::now();
            if unsafe { perform_action(*item, "AXPress") } != kAXErrorSuccess {
                return None;
            }
            let unchanged = page.is_some_and(|page| {
                page.settle(pressed_at) == crate::ax::web_effect::PageChange::Unchanged
            });
            Some(HitTestPress::WebPopupItem { role, unchanged })
        }
        HitTestTarget::Element(element) => {
            let delivered = if focus_only {
                crate::input::ax_actions::focus_element(*element as usize).is_ok()
            } else {
                unsafe { perform_action(*element, "AXPress") == kAXErrorSuccess }
            };
            delivered.then_some(HitTestPress::Acted)
        }
    }
}

/// Report a completed background PX hit-test AX action, with the window and
/// foreground changes it made, as the element-token AX path does.
pub(super) fn hit_test_press(
    outcome: HitTestPress,
    focus_only: bool,
    changes: &Changes,
) -> DeliveryOutcome {
    let action = if focus_only { "AXFocused" } else { "AXPress" };
    let sent = DeliveryOutcome::sent(ActionTransport::MacosAxAction, ActualDelivery::Background)
        .by(action);
    let (sent, suspicion) = match outcome {
        HitTestPress::Acted => (sent, None),
        // A background pointer click would close the popup without choosing.
        HitTestPress::WebPopupItem { role, unchanged } => (
            sent.detail(format!(
                "pressed the {role} under the point: it is an item of an open web popup"
            )),
            unchanged.then_some(NoopSuspicion::BackgroundWebUnchanged),
        ),
    };
    ax_click_outcome(sent, suspicion, changes)
}

/// What the background PX hit-test did with the element under the point.
pub(super) enum HitTestPress {
    /// Pressed or focused the element under the point.
    Acted,
    /// Pressed an item of an open web popup in place of the pixel click
    /// (#7696). `unchanged`: the browser window read the same through the
    /// settle window after the press.
    WebPopupItem { role: String, unchanged: bool },
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A background pixel click presses the element at its point through
//! accessibility when that element takes a press.

use super::element::{in_web_area, watches_page_after_press, Clicked};
use super::press::PressProbe;
use crate::{
    ax::{
        bindings::{
            copy_string_attr, element_at_screen_position, kAXErrorSuccess, perform_action, Ax,
        },
        exact_target::{sheet_target, SheetTarget},
        web_effect::PageProbe,
    },
    element_effect::supports_press,
    events::AxWait,
    os::{
        guarded::{act_guarded, changes_since},
        menu,
        pixel_focus::is_window_role,
    },
    windows::ActionWindowSnapshot,
};
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery},
    desktop_state::{spawn_blocking, Dispatch},
    os::{DeliveryOutcome, Refusal},
};
use std::time::Instant;

/// The element of `window_id` at a screen point. The hit-test can return a same-process sibling's.
pub(super) fn element_at(pid: i32, window_id: u32, (x, y): (f64, f64)) -> Option<Ax> {
    unsafe {
        element_at_screen_position(pid, x, y).filter(|element| {
            crate::ax::exact_target::element_window_id(**element)
                .is_some_and(|window| window.is(window_id))
        })
    }
}

/// The menu check already reads the element at the point, and its focusability for `focus`.
pub(super) struct UnderPoint {
    element: Option<Ax>,
    focusable_role: Option<bool>,
}

pub(super) fn focusable_role(role: Option<&str>) -> bool {
    !role.is_some_and(is_window_role)
}

/// Refuse a background pixel click that would open a menu and so raise its window. Returns the
/// element read at the point, or `None` when it must be read again.
pub(super) async fn refuse_menu_at(
    snapshot: &mut ActionWindowSnapshot,
    pid: i32,
    wid: u32,
    point: (f64, f64),
    context: bool,
    focus_only: bool,
) -> Result<Option<UnderPoint>, Refusal> {
    snapshot.invalidate_on_screen_if_epoch_changed();
    let mut windows = std::mem::take(snapshot.on_screen_mut());
    let read = spawn_blocking(move || {
        let mut waited = false;
        let mut focusable = None;
        let hit = element_at(pid, wid, point);
        windows.clear_if_stale_for_snapshot(cua_driver_core::desktop_state::desktop().snapshot());
        let refusal = hit.as_ref().and_then(|element| {
            let role = unsafe { copy_string_attr(**element, "AXRole") };
            if focus_only {
                focusable = Some(focusable_role(role.as_deref()));
            }
            menu::raise::background_menu_refusal(
                (pid, wid),
                None,
                **element,
                role.as_deref().unwrap_or(""),
                context,
                &mut windows,
                &mut waited,
            )
        });
        (refusal, hit, focusable, windows, waited)
    })
    .await;
    match read {
        Ok((Some(refusal), ..)) => Err(refusal),
        Ok((None, element, focusable_role, windows, false)) => {
            *snapshot.on_screen_mut() = windows;
            Ok(Some(UnderPoint {
                element,
                focusable_role,
            }))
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

/// Press (or focus) the element under a background pixel click, when it takes one. `Err(None)`:
/// nothing there does, and nothing was sent.
pub(super) async fn press_under_point(
    snapshot: &mut ActionWindowSnapshot,
    pid: i32,
    wid: u32,
    point: (f64, f64),
    focus_only: bool,
    under_point: Option<UnderPoint>,
) -> Result<DeliveryOutcome, Option<FailedPress>> {
    let watch_page = watches_page_after_press();
    let mut read = std::mem::take(snapshot);
    let turn = spawn_blocking(move || {
        let target =
            resolve_hit_test_target(under_point, focus_only, || element_at(pid, wid, point));
        // An AXPress or AXFocused write can make a background app self-activate or
        // open a window, so it is guarded and watched like a token press.
        let pressed = target.map(|target| {
            let prior_front = read.prior_front();
            let press = || dispatch_hit_test_target(pid, wid, target, focus_only, watch_page);
            let origin = "click.px_hit_test";
            let windows = read.on_screen_mut();
            let (pressed, before) = act_guarded(Some(pid), prior_front, origin, windows, press);
            (prior_front, pressed, before)
        });
        (read, pressed)
    });
    let (prior_front, pressed, before) = match turn.await {
        Ok((read, pressed)) => {
            *snapshot = read;
            // The hit-test alone is strictly read-only: a miss keeps the snapshot.
            pressed.ok_or(None)?
        }
        Err(error) => {
            crate::apps::invalidate_frontmost_pid_cache();
            return Err(Some(FailedPress {
                prior_front: None,
                error: format!("task error: {error}"),
            }));
        }
    };
    let changes = changes_since(before).await;
    // The attempt may have changed windows or focus.
    snapshot.invalidate_after_mutation();
    let error = match pressed {
        Ok(Some(press)) => return Ok(changes.after(press)),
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

/// Reuse the menu check's hit and focusability, including a miss or an unreadable role.
/// A wait during the check invalidates both observations.
fn resolve_hit_test_target(
    under_point: Option<UnderPoint>,
    focus_only: bool,
    read_hit: impl FnOnce() -> Option<Ax>,
) -> Option<HitTestTarget> {
    let (hit, cached_focusable) = match under_point {
        Some(UnderPoint {
            element: Some(element),
            focusable_role,
        }) => (element, focusable_role),
        Some(UnderPoint { element: None, .. }) => return None,
        None => (read_hit()?, None),
    };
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
        || {
            cached_focusable.unwrap_or_else(|| {
                focusable_role(unsafe { copy_string_attr(element, "AXRole") }.as_deref())
            })
        },
        || web_path.is_some() || unsafe { in_web_area(element) },
        || unsafe { crate::ax::bindings::copy_action_names(element) },
    )
    .then_some(HitTestTarget::Element(hit))
}

/// Whether the hit-test acts on the element itself instead of the routed pixel click. An element
/// that does not advertise AXPress can accept one and do nothing (#7086, #4864). Web content is
/// never pressed: that drops the coordinates, so a canvas or a caret placement never sees the click
/// (#5484).
pub(super) fn hit_test_acts_on(
    focus_only: bool,
    focusable: impl FnOnce() -> bool,
    in_web_content: impl FnOnce() -> bool,
    advertised: impl FnOnce() -> Vec<String>,
) -> bool {
    if focus_only {
        return focusable();
    }
    !in_web_content() && advertised().iter().any(|action| action == "AXPress")
}

/// Dispatch the AX mutation for a resolved background PX hit-test target.
/// `None` when the element did not take it.
pub(super) fn dispatch_hit_test_target(
    pid: i32,
    wid: u32,
    target: HitTestTarget,
    focus_only: bool,
    watch_page: bool,
) -> anyhow::Result<Option<DeliveryOutcome>> {
    let (element, popup, page) = match target {
        HitTestTarget::WebPopupItem { item, role } => {
            let page = match watch_page.then(|| sheet_target(&item)).flatten() {
                Some(SheetTarget::Clear(host)) => host
                    .web_window
                    .and_then(|window| PageProbe::before_press(pid, &role, window)),
                _ => None,
            };
            (item, Some(role), page)
        }
        HitTestTarget::Element(element) if focus_only => {
            return Ok(crate::input::ax_actions::focus_element(*element as usize)
                .ok()
                .map(|_| hit_test_press(true, None)));
        }
        HitTestTarget::Element(element) => (element, None, None),
    };
    let probe = popup
        .as_deref()
        .is_none_or(supports_press)
        .then(|| PressProbe::before(&element, wid, popup.as_ref().map(|_| pid)))
        .flatten();
    // The page or control read may have outlived the request.
    Dispatch::current().admit()?;
    let wait = AxWait::for_element(pid);
    let pressed_at = Instant::now();
    if unsafe { perform_action(*element, "AXPress") } != kAXErrorSuccess {
        return Ok(None);
    }
    let sent = hit_test_press(false, popup.as_deref());
    Ok(Some(
        Clicked::from(sent)
            .observe(probe, page, &wait, pressed_at, watch_page)
            .finish(),
    ))
}

/// Native and popup hits use the same readback and no-op rules as token presses.
pub(super) fn hit_test_press(focus_only: bool, popup: Option<&str>) -> DeliveryOutcome {
    let action = if focus_only { "AXFocused" } else { "AXPress" };
    let sent = DeliveryOutcome::sent(ActionTransport::MacosAxAction, ActualDelivery::Background)
        .by(action);
    match popup {
        Some(role) => sent.detail(format!(
            "pressed the {role} under the point: it is an item of an open web popup"
        )),
        None => sent,
    }
}

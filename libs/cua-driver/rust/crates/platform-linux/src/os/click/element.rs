// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A click on the element a token observed. Every route acts on that object or
//! on its place, never on whatever has its index now.

use super::{rounded, Press};
use crate::{
    atspi::{
        element_showing_observed, input_may_have_landed, is_focus_taking_role,
        is_window_membership_unproven, native::hit_test, perform_action_observed,
        snapshot::CachedElement, TokenElement,
    },
    input::{
        delivery::{BackgroundUnavailable, DeliveryMode},
        focus_guard,
        focus_report::with_focus_guard,
        foreground, real_pointer_input_available, Request,
    },
    interaction::ForegroundGuard,
    os::{
        element::{element_screen_center, scope_unproven},
        reach,
        refuse::{element_refusal, may_have_landed, no_other_way, stale_element, worked},
        sent,
    },
    wayland::is_wayland,
};
use anyhow::Error;
use cua_driver_core::{
    action_record::{ActionEffect, ActionTransport},
    desktop_state::spawn_blocking,
    os::{DeliveryOutcome, Effect, Refusal, RefusalCode},
};
use std::time::Duration;

/// Upper bound for one AT-SPI element operation (bounds lookup / action).
/// The AT-SPI layer bounds single bus calls, but a full tree walk over a large
/// GTK/VCL window chains many of them; observed stalls ran to minutes.
const ELEMENT_AX_BUDGET: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub(super) enum Way {
    /// The element's own action first: it does what a click would.
    Act,
    /// Press its place, or that of the element that owns the place now.
    Press { redirected: Option<String> },
    /// Raise the X11 window and run the element's action: it has no point.
    ActInFront { hidden: String },
}

/// Menubar entries and the items of an open menu.
fn is_menu_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "menu" | "menu item" | "check menu item" | "radio menu item"
    )
}

fn no_bounds(index: usize, why: impl std::fmt::Display) -> Refusal {
    let detail = format!("element [{index}] has no usable place on the screen: {why}");
    Refusal::new(RefusalCode::ElementNotVisible, detail).reason("element_bounds_unavailable")
}

/// The cursor glides to an element before its click. A failed lookup skips
/// only the glide, except a window-membership failure, which refuses.
fn placement(
    looked_up: anyhow::Result<(f64, f64)>,
    xid: u64,
) -> Result<Option<(f64, f64)>, Refusal> {
    match looked_up {
        Err(error) if is_window_membership_unproven(&error) => Err(scope_unproven(xid, &error)),
        looked_up => Ok(looked_up.ok()),
    }
}

/// How the click reaches the element, and its place on the screen.
pub(super) async fn way(
    pid: u32,
    xid: u64,
    token: &TokenElement,
    press: &Press,
    delivery: DeliveryMode,
) -> Result<(Way, Option<(f64, f64)>), Refusal> {
    let placed = token.clone();
    let lookup = spawn_blocking(move || element_screen_center(pid, &placed, Some(xid)));
    let looked_up = match tokio::time::timeout(ELEMENT_AX_BUDGET, lookup).await {
        Ok(looked_up) => looked_up.map_err(Error::from).flatten(),
        Err(elapsed) => Err(elapsed.into()),
    };
    let place = placement(looked_up, xid)?;
    if delivery.is_foreground() && !is_wayland() {
        return in_front(pid, xid, token, press, place).await;
    }
    let presses = !is_wayland() && needs_press(pid, &token.observed, delivery).await?;
    if press.plain_left() && !presses {
        return Ok((Way::Act, place));
    }
    Ok((Way::Press { redirected: None }, place))
}

/// Whether only a button press does what a click on the element would.
async fn needs_press(
    pid: u32,
    observed: &CachedElement,
    delivery: DeliveryMode,
) -> Result<bool, Refusal> {
    let real_pointer = real_pointer_input_available();
    // An AT-SPI action can open a menu or press a button, but it cannot give
    // an entry / spin button / slider the widget focus a following type_text
    // needs (GIMP spin scales, VS Code settings inputs).
    if is_focus_taking_role(&observed.role) {
        if real_pointer {
            return Ok(true);
        }
        reach::admit_chromium(pid, delivery)?;
        return Err(BackgroundUnavailable::FocusedInputOnly.refusal());
    }
    // LibreOffice VCL declines or ignores a menu entry's action, and GTK opens
    // the menu without the pointer grab a following item click expects. An
    // entry that is not showing has no point to press: gail (GTK2, GIMP) never
    // marks menu items showing, open or closed, and an item of a closed menu
    // is still reached through its action.
    if !real_pointer || !is_menu_role(&observed.role) {
        return Ok(false);
    }
    let observed = observed.clone();
    let showing = spawn_blocking(move || element_showing_observed(&observed)).await;
    Ok(!matches!(showing, Ok(Ok(false))))
}

/// How a foreground click reaches the element on X11, behaving like a user
/// when it is really on screen. A degenerate centre (the walk answering (0,0)
/// for an item whose menu is closed is the GNOME hot corner) is never clicked.
async fn in_front(
    pid: u32,
    xid: u64,
    token: &TokenElement,
    press: &Press,
    place: Option<(f64, f64)>,
) -> Result<(Way, Option<(f64, f64)>), Refusal> {
    let (index, observed) = (token.index, token.observed.clone());
    let point = spawn_blocking(move || point_on_screen(pid, xid, &observed, place));
    let place = match point.await.map_err(Refusal::task)? {
        Ok(place) => place,
        Err(hidden) if token.observed.object_ref.is_some() && press.plain_left() => {
            return Ok((Way::ActInFront { hidden }, None))
        }
        Err(hidden) => return Err(no_bounds(index, hidden)),
    };
    // Ask the toolkit who owns this point before pressing it: a snapshot frame
    // is where the toolkit *said* the element is, and a hidden sibling view (a
    // QFileDialog's off-page QListView mirroring the visible QTreeView) can
    // report a frame nothing is drawn at. Web content is exempt: Chromium's
    // GetAccessibleAtPoint answers with an unrelated `panel` for it.
    let object = token.observed.object_ref.clone();
    let Some(object) = object.filter(|_| !token.observed.in_web_content) else {
        return Ok((Way::Press { redirected: None }, Some(place)));
    };
    let (x, y) = rounded(place);
    let owner = spawn_blocking(move || hit_test::point_ownership(pid, xid, &object, x, y)).await;
    match owner {
        Ok(hit_test::PointOwnership::Redirect {
            target,
            screen_point: (x, y),
            ..
        }) => {
            let redirected = Some(target.describe());
            let place = (f64::from(x), f64::from(y));
            Ok((Way::Press { redirected }, Some(place)))
        }
        // No hint to press a nearby pixel: that would go around the obstruction.
        Ok(hit_test::PointOwnership::Mismatch { owner }) => {
            let owner = owner.describe();
            let detail = format!("{owner} owns element [{index}]'s point ({x}, {y})");
            Err(Refusal::new(RefusalCode::ElementNotVisible, detail)
                .reason("point_owned_by_another_element"))
        }
        _ => Ok((Way::Press { redirected: None }, Some(place))),
    }
}

/// Where a foreground click may put the user's pointer, or why nowhere.
fn point_on_screen(
    pid: u32,
    xid: u64,
    observed: &CachedElement,
    place: Option<(f64, f64)>,
) -> Result<(f64, f64), String> {
    // The object's own state decides whether it is on screen at all: a menu
    // item in a closed menu still answers a (stale or zero) extent.
    match element_showing_observed(observed) {
        Ok(true) => {}
        Ok(false) => {
            let role = &observed.role;
            return Err(format!(
                "the {role} is not showing (its menu or page is closed)"
            ));
        }
        Err(error) => tracing::debug!("showing state of [{}]: {error:#}", observed.key),
    }
    let place = place.ok_or("no usable on-screen bounds were resolved for it")?;
    let (x, y) = rounded(place);
    let inside = crate::x11::window_info(xid).is_some_and(|window| {
        x >= window.x
            && y >= window.y
            && x < window.x + window.width as i32
            && y < window.y + window.height as i32
    });
    // The centre is outside the named window: a popup menu of the same
    // process (an open menu's item) is the one legitimate case.
    let in_popup = || {
        crate::input::popup_under_screen_point(x, y)
            .is_some_and(|popup| popup.pid.is_none_or(|owner| owner == pid))
    };
    if inside || in_popup() {
        return Ok(place);
    }
    Err(format!(
        "its centre ({x}, {y}) lies outside window {xid} and every popup of pid {pid}"
    ))
}

/// Why the action of an element without a point failed. One that failed after
/// it was sent may have clicked, so it never says that nothing was sent.
fn action_refusal(index: usize, hidden: &str, error: Error) -> Refusal {
    let refusal = foreground::error_code(&error).is_none()
        && !input_may_have_landed(&error)
        && !error.is::<crate::atspi::native::CachedElementGone>();
    if refusal {
        return no_bounds(index, format!("{hidden}; its action failed ({error:#})"));
    }
    element_refusal(Some(index), error)
}

/// The element's action with its window raised.
pub(super) fn act_in_front(
    front: &ForegroundGuard,
    token: &TokenElement,
    hidden: &str,
) -> Result<DeliveryOutcome, Refusal> {
    let acted = front.run(|req| perform_action_observed(req, &token.observed));
    let (_, suspected_noop, unacknowledged) =
        acted.map_err(|error| action_refusal(token.index, hidden, error))?;
    let sent = sent::in_front(ActionTransport::LinuxAtSpiAction);
    if suspected_noop {
        return Ok(no_other_way(sent));
    }
    if unacknowledged {
        // No doAction reply arrived in time: a coincidental window change
        // can't confirm what AT-SPI itself never did.
        front.later(|sent| sent.effect(ActionEffect::Unverifiable));
    }
    Ok(sent)
}

/// The element's own action, or `None` when it has none that is safe to
/// follow with a press.
pub(super) async fn act(
    pid: u32,
    xid: u64,
    token: &TokenElement,
    delivery: DeliveryMode,
    foreground_seat: bool,
) -> Option<Result<DeliveryOutcome, Refusal>> {
    let (index, observed) = (token.index, token.observed.clone());
    let act = move || perform_action_observed(Request::default(), &observed);
    // On X11 an action can open a menu (GTK/VCL grab the keyboard and
    // activate the toplevel) or map a dialog mutter then focuses: snapshot,
    // act, restore. Native Wayland does not expose the focus over X11. A
    // missing action stays apart from a guard or worker failure, since
    // `Err` from the worker body revokes the dispatch for the fallback.
    let guarded = move || match is_wayland() {
        true => Ok((act(), None)),
        false => focus_guard::accessibility(Request::default(), pid, xid, || Ok(act())),
    };
    let attempt = tokio::time::timeout(ELEMENT_AX_BUDGET, spawn_blocking(guarded)).await;
    let Ok(attempt) = attempt else {
        // It may still land, so nothing offers to send it again.
        let detail = format!(
            "the accessibility action of element [{index}] did not answer in {ELEMENT_AX_BUDGET:?}"
        );
        return Some(Err(Refusal::new(RefusalCode::AppUnresponsive, detail)
            .reason("ax_timeout")
            .effect(Effect::Uncertain)));
    };
    let (answer, guard) = match worked(attempt) {
        Ok(answered) => answered,
        Err(refusal) => return Some(Err(refusal)),
    };
    match answer {
        Ok((_, suspected_noop, _)) => {
            let sent = DeliveryOutcome::sent(ActionTransport::LinuxAtSpiAction, delivery);
            let sent = if suspected_noop {
                no_other_way(sent)
            } else {
                sent
            };
            Some(Ok(with_focus_guard(sent, guard.as_ref())))
        }
        // Sent and failed, or uncertain before the user's own seat would
        // replay it: a press on top of it would click twice.
        Err(error) => stale_element(index, &error)
            .or_else(|| {
                let uncertain = foreground_seat || input_may_have_landed(&error);
                uncertain.then(|| may_have_landed(&error))
            })
            .map(Err),
    }
}

#[cfg(test)]
#[path = "element_tests.rs"]
mod tests;

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A click on the element a token observed. Every route acts on that object or
//! on its place, never on whatever has its index now.

use super::{
    click_may_have_landed, naming_focused_cell, rounded, wayland, with_foreground_report, Press,
};
use crate::{
    atspi::{
        element_showing_observed, input_may_have_landed, is_focus_taking_role,
        is_window_membership_unproven, native::hit_test, perform_action_observed,
        snapshot::CachedElement, TokenElement,
    },
    input::{
        action::spawn_blocking_bounded,
        delivery::{BackgroundUnavailable, DeliveryMode},
        focus_guard, foreground, real_pointer_input_available, ForegroundOptions, Request,
    },
    interaction::{session_policy, with_x11_foreground},
    os::{
        backend::Native,
        budget::foreground_budget,
        cursor,
        element::{
            checked_element_local_coords, element_screen_center, prove_token_element,
            refuse_if_disabled, resolve_element_local_coords, scope_unproven,
        },
        reach,
        refuse::{input_refusal, note_action_still_running, stale_element, worked},
        sent::{with_focus_guard, x11_background_click},
    },
    registry::ToolState,
    wayland::{
        agent_seat::{
            self,
            DeliveryRoute::{self, Background, Foreground},
        },
        is_wayland, seat_input,
    },
};
use cua_driver_core::{
    action_record::{ActionEffect, ActionTransport, ActualDelivery, EvidenceKind},
    desktop_state::{spawn_blocking, Dispatch},
    os_backend::{
        non_ax_escalation, Click, DeliveryOutcome, Input, InputFault, Refusal, Silent, Unreachable,
    },
};
use cursor_overlay::{OverlayCommand, OVERLAY};
use std::time::Duration;

/// Upper bound for one AT-SPI element operation (bounds lookup / action).
/// The AT-SPI layer bounds single bus calls, but a full tree walk over a large
/// GTK/VCL window chains many of them; observed stalls ran to minutes.
const ELEMENT_AX_BUDGET: Duration = Duration::from_secs(30);

pub(crate) struct Aim {
    xid: u64,
    token: TokenElement,
    press: Press,
    /// The element's centre on the screen.
    place: Option<(f64, f64)>,
    way: Way,
}

enum Way {
    /// Raise the X11 window and press the element's centre.
    Press { redirected: Option<String> },
    /// Raise the X11 window and run the element's action: it has no point.
    Act { hidden: String },
    /// Without the user's pointer, or through Wayland's: the element's action
    /// first where it does what a click would.
    Semantic {
        seat: Option<DeliveryRoute>,
        act: bool,
    },
}

/// Menubar entries and the items of an open menu.
fn is_menu_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "menu" | "menu item" | "check menu item" | "radio menu item"
    )
}

fn no_bounds(index: usize, reason: String, action_error: Option<String>) -> Refusal {
    let why = Unreachable::NoBounds {
        index,
        reason,
        action_error,
    };
    let tool = "click";
    InputFault::Element { tool, why }.into()
}

/// The cursor glides to an element before its click. A failed lookup skips
/// only the glide, except a window-membership failure, which refuses.
fn placement(
    looked_up: anyhow::Result<(f64, f64)>,
    xid: u64,
) -> Result<Option<(f64, f64)>, Refusal> {
    match looked_up {
        Err(error) if is_window_membership_unproven(&error) => {
            Err(scope_unproven("click", xid, &error))
        }
        looked_up => Ok(looked_up.ok()),
    }
}

pub(super) async fn aim(
    input: &Input<Native, Click>,
    press: &Press,
    seat: Option<DeliveryRoute>,
) -> Result<Option<Aim>, Refusal> {
    let (pid, delivery) = (input.pid, input.call.delivery);
    let Some(token) = prove_token_element(pid, &input.element, "click").await? else {
        return Ok(None);
    };
    refuse_if_disabled(pid, input.window_id, Some(&token), "click").await?;
    let (xid, press) = (input.window_id.unwrap_or_default(), press.clone());
    if seat.is_none() && is_wayland() && press.modified() {
        return Err(wayland::unmodified_only("element"));
    }
    let placed = token.clone();
    let lookup = spawn_blocking(move || element_screen_center(pid, &placed, Some(xid)));
    let looked_up = match tokio::time::timeout(ELEMENT_AX_BUDGET, lookup).await {
        Ok(Ok(looked_up)) => looked_up,
        Ok(Err(error)) => Err(error.into()),
        Err(elapsed) => Err(elapsed.into()),
    };
    let mut place = placement(looked_up, xid)?;
    let way = if is_wayland() {
        let act = press.plain_left();
        Way::Semantic { seat, act }
    } else if delivery.is_foreground() {
        let (way, point) = in_front(pid, xid, &token, &press, place).await?;
        place = point;
        way
    } else {
        let act = !needs_press(pid, &token.observed, delivery).await? && press.plain_left();
        Way::Semantic { seat, act }
    };
    Ok(Some(Aim {
        xid,
        token,
        press,
        place,
        way,
    }))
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
            return Ok((Way::Act { hidden }, None))
        }
        Err(hidden) => return Err(no_bounds(index, hidden, None)),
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
    Ok(match owner {
        Ok(hit_test::PointOwnership::Redirect {
            target,
            screen_point: (x, y),
            ..
        }) => {
            let redirected = Some(target.describe());
            (
                Way::Press { redirected },
                Some((f64::from(x), f64::from(y))),
            )
        }
        Ok(hit_test::PointOwnership::Mismatch { owner }) => {
            let why = Unreachable::PointOwned {
                index,
                at: (x, y),
                owner: owner.describe(),
            };
            return Err(InputFault::Element { tool: "click", why }.into());
        }
        _ => (Way::Press { redirected: None }, Some(place)),
    })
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

/// What the element's own action answered, sent over `delivery`.
fn acted(delivery: impl Into<ActualDelivery>, suspected_noop: bool) -> DeliveryOutcome {
    let sent = DeliveryOutcome::sent(ActionTransport::LinuxAtSpiAction, delivery);
    if !suspected_noop {
        return sent;
    }
    let (kind, reason) = non_ax_escalation(is_wayland());
    sent.effect(ActionEffect::SuspectedNoop)
        .escalate(kind, reason)
}

/// The action did not finish within [`ELEMENT_AX_BUDGET`]. It may still land,
/// so nothing offers to send it again before the caller has looked.
fn action_timed_out(index: usize) -> Refusal {
    let detail = format!(
        "the AT-SPI action for element [{index}] did not complete within \
         {ELEMENT_AX_BUDGET:?}; its effect is unknown. Take a screenshot; only if the \
         click did not land, retry by pixel (x/y) or with delivery_mode:\"foreground\"."
    );
    let (tool, why) = ("click", Silent::Action { detail });
    InputFault::Silent { tool, why }.into()
}

/// Why the action of an element without a point failed. One that failed after
/// it was sent may have clicked, so it never says that no input was sent.
fn action_refusal(index: usize, hidden: String, error: anyhow::Error) -> Refusal {
    if input_may_have_landed(&error) {
        return click_may_have_landed(&error);
    }
    if let Some(stale) = stale_element("click", index, &error) {
        return stale;
    }
    if foreground::error_code(&error).is_some() {
        return input_refusal(error);
    }
    no_bounds(index, hidden, Some(format!("{error:#}")))
}

impl Aim {
    pub(super) fn show(&self, state: &ToolState, cursor_id: &str) {
        if self.xid != 0 && (self.place.is_some() || matches!(self.way, Way::Act { .. })) {
            OVERLAY.send(cursor_id, OverlayCommand::PinAbove(self.xid));
        }
        if let Some((x, y)) = self.place {
            cursor::reveal(state, cursor_id, x, y, true);
        }
    }

    pub(super) async fn click(
        self,
        input: Input<Native, Click>,
    ) -> Result<DeliveryOutcome, Refusal> {
        match (&self.way, self.place) {
            (Way::Press { redirected }, Some(place)) => {
                let redirected = redirected.clone();
                let sent = self.press.in_front(self.xid, move || Ok(place)).await?;
                let sent = sent.at(place.0, place.1);
                Ok(match redirected {
                    Some(target) => sent.evidence(
                        EvidenceKind::NativeApiResult,
                        format!("redirected the press to {target}"),
                    ),
                    None => sent,
                })
            }
            (Way::Press { .. }, None) => {
                let reason = "no usable on-screen bounds were resolved for it".to_owned();
                Err(no_bounds(self.token.index, reason, None))
            }
            (Way::Act { hidden }, _) => {
                let hidden = hidden.clone();
                self.act_in_front(hidden).await
            }
            (&Way::Semantic { seat, act }, _) => {
                if act {
                    if let Some(answer) = self.act(&input, seat).await {
                        return note_action_still_running(answer, input.pid).await;
                    }
                    Dispatch::current().check().map_err(input_refusal)?;
                }
                match seat {
                    Some(route) => self.by_seat(&input, route).await,
                    None => self.by_pointer(&input).await,
                }
            }
        }
    }

    /// The element's action with its window raised.
    async fn act_in_front(self, hidden: String) -> Result<DeliveryOutcome, Refusal> {
        let (xid, index, observed) = (self.xid, self.token.index, self.token.observed);
        let act = move |req: Request<'_>| {
            let (options, policy) = (ForegroundOptions::pointer(), session_policy().click);
            with_x11_foreground(req, xid, options, policy, |req| {
                perform_action_observed(req, &observed)
            })
        };
        let sent = spawn_blocking_bounded("foreground click", foreground_budget(0), act);
        let ((_, suspected_noop, unacknowledged), report) = sent
            .await
            .map_err(Refusal::task)?
            .map_err(|error| action_refusal(index, hidden, error))?;
        let sent = with_foreground_report(acted(ActualDelivery::Foreground, false), &report);
        Ok(if suspected_noop {
            let (kind, reason) = non_ax_escalation(is_wayland());
            sent.effect(ActionEffect::SuspectedNoop)
                .escalate(kind, reason)
        } else if unacknowledged {
            // No doAction reply arrived in time: a coincidental window
            // change can't confirm what AT-SPI itself never did.
            sent.effect(ActionEffect::Unverifiable)
        } else {
            sent
        })
    }

    /// The element's own action, or `None` when it has none that is safe to
    /// follow with a press.
    async fn act(
        &self,
        input: &Input<Native, Click>,
        seat: Option<DeliveryRoute>,
    ) -> Option<Result<DeliveryOutcome, Refusal>> {
        let (pid, xid, index) = (input.pid, self.xid, self.token.index);
        let observed = self.token.observed.clone();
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
            return Some(Err(action_timed_out(index)));
        };
        let (answer, guard) = match worked(attempt) {
            Ok(answered) => answered,
            Err(refusal) => return Some(Err(refusal)),
        };
        match answer {
            Ok((_, suspected_noop, _)) => {
                let sent = acted(input.call.delivery, suspected_noop);
                Some(Ok(with_focus_guard(sent, guard.as_ref())))
            }
            // Sent and failed, or uncertain before the user's own seat would
            // replay it: a press on top of it would click twice.
            Err(error) => stale_element("click", index, &error)
                .or_else(|| {
                    let uncertain = seat == Some(Foreground) || input_may_have_landed(&error);
                    uncertain.then(|| click_may_have_landed(&error))
                })
                .map(Err),
        }
    }

    async fn by_seat(
        self,
        input: &Input<Native, Click>,
        route: DeliveryRoute,
    ) -> Result<DeliveryOutcome, Refusal> {
        let (pid, xid) = (input.pid, self.xid);
        let click = move || {
            let (_, x, y) = resolve_element_local_coords(pid, &self.token, Some(xid))?;
            anyhow::Ok(agent_seat::Input::from(self.press.by_seat((x, y))))
        };
        if route == Background {
            return seat_input::send(&input.call, pid, xid, route, click).await;
        }
        let Ok(Ok(click)) = spawn_blocking(click).await else {
            let detail = "could not resolve exact element coordinates";
            return Err(seat_input::refusal(route, detail));
        };
        seat_input::send(&input.call, pid, xid, route, move || Ok(click)).await
    }

    /// Press the element's centre: through Wayland's pointer, or behind the
    /// focus on X11. An event the toolkit would drop is refused, never
    /// reported as a click.
    async fn by_pointer(self, input: &Input<Native, Click>) -> Result<DeliveryOutcome, Refusal> {
        let (pid, xid, delivery) = (input.pid, self.xid, input.call.delivery);
        reach::admit_chromium(pid, delivery)?;
        let Self { token, press, .. } = self;
        if is_wayland() {
            reach::admit_wayland_focus(delivery, true)?;
            let click =
                move |req: Request<'_>| wayland::click_element(req, pid, xid, &token, &press);
            let sent = spawn_blocking_bounded("element click", foreground_budget(0), click).await;
            let sent = sent.map_err(Refusal::task)?;
            let transport = sent.map_err(|error| wayland::refusal(error, delivery))?;
            return Ok(naming_focused_cell(DeliveryOutcome::sent(transport, delivery), pid).await);
        }
        let cursor_id = cursor::key(&input.call);
        let click = move |req: Request<'_>| {
            if press.is_dropped_by(pid, real_pointer_input_available()) {
                return Ok(None);
            }
            let (xid, x, y) = checked_element_local_coords(pid, &token, Some(xid))?;
            let at = (x as i32, y as i32);
            x11_background_click(req, pid, || press.behind(req, &cursor_id, xid, at)).map(Some)
        };
        let sent = spawn_blocking_bounded("element click", foreground_budget(0), click).await;
        let route = worked(sent)?
            .ok_or_else(|| BackgroundUnavailable::SyntheticPointerDropped.refusal())?;
        Ok(naming_focused_cell(route.outcome(delivery), pid).await)
    }
}

#[cfg(test)]
#[path = "element_tests.rs"]
mod tests;

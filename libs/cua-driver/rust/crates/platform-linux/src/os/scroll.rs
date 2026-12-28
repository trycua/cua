// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::{
    backend::Native,
    budget::foreground_budget,
    cursor,
    element::{
        desktop_input_space, element_local_center, local_point, prove_token_element,
        screenshot_scale, window_center, window_local_to_screen,
    },
    reach,
    refuse::{input_refusal, stale_element, worked},
    sent::{behind, in_front, on_desktop},
};
use crate::{
    atspi::{ScrollProgress, TokenElement},
    input::{
        action::spawn_blocking_bounded, focus_guard::guarded, focus_report::with_focus_guard,
        ForegroundOptions, Request, VirtualPointerScroll,
    },
    interaction::{session_policy, ForegroundGuard, Front},
    toolkit::{is_webkitgtk_embedder, synthetic_pointer_is_dropped},
    wayland::{
        agent_seat::{
            self,
            DeliveryRoute::{self, Background},
        },
        compositor::page_detents,
        is_inject_mode, is_wayland, seat_input, window_local_to_output,
    },
};
use cua_driver_contract::{ScrollBy, ScrollDirection};
use cua_driver_core::os::Sent;
use cua_driver_core::{
    action_record::{ActionEffect, ActionTransport, ActualDelivery},
    desktop_state::{spawn_blocking, Window},
    os::{Aimed, Attempt, DeliveryOutcome, Input, Refusal, Scroll},
};
use cursor_overlay::{OverlayCommand, OVERLAY};

/// Wheel detents for a compositor scroll: one per line, and per page as many
/// as the compositor takes for one.
fn wheel_ticks(amount: usize, by: ScrollBy, page_detents: usize) -> u32 {
    let detents = match by {
        ScrollBy::Page => amount * page_detents,
        ScrollBy::Line => amount,
    };
    detents as u32
}

#[cfg(test)]
#[test]
fn a_niri_page_scroll_sends_more_than_one_detent_per_page() {
    // `by: "page"` used to send `amount` detents, the same as lines: two
    // pages moved a WebKitGTK scroller 80 px under niri, less than its
    // 128 px viewport.
    let niri = agent_seat::PAGE_WHEEL_DETENTS;
    assert_eq!(wheel_ticks(2, ScrollBy::Line, niri), 2);
    assert_eq!(wheel_ticks(2, ScrollBy::Page, niri), 2 * niri as u32);
    // Sway, KWin and GNOME keep their earlier page scroll.
    assert_eq!(wheel_ticks(2, ScrollBy::Page, 1), 2);
}

/// The X11 button of a wheel detent.
fn wheel_button(direction: ScrollDirection) -> u8 {
    match direction {
        ScrollDirection::Up => 4,
        ScrollDirection::Down => 5,
        ScrollDirection::Left => 6,
        ScrollDirection::Right => 7,
    }
}

/// What the AT-SPI scroll actions did. One that stopped early may have moved
/// the view, so nobody may send it again unread.
fn atspi_scroll(
    progress: ScrollProgress,
    delivery: impl Into<ActualDelivery>,
) -> Result<DeliveryOutcome, Refusal> {
    let count = progress.acknowledged;
    let mode = if progress.complete {
        delivery.into()
    } else {
        ActualDelivery::Unknown
    };
    let mut sent = DeliveryOutcome::sent(ActionTransport::LinuxAtSpiAction, mode)
        .detail(format!("AT-SPI acknowledged {count} scroll action(s)"));
    if count > 0 {
        sent = sent.counted(count);
    }
    if progress.complete {
        return Ok(sent);
    }
    if count > 0 {
        sent = sent.effect(ActionEffect::Partial);
    }
    let why = progress.detail.as_deref().unwrap_or("unknown outcome");
    Err(sent.lost(format!(
        "the accessibility scroll stopped after {count} acknowledged action(s): {why}"
    )))
}

#[cfg(test)]
#[test]
fn atspi_scroll_outcomes_preserve_uncertainty_and_acknowledged_count() {
    let scroll = |complete, acknowledged| {
        let progress = ScrollProgress {
            acknowledged,
            complete,
            detail: None,
        };
        atspi_scroll(progress, ActualDelivery::Background)
    };
    let record = scroll(true, 2).unwrap().record;
    assert_eq!(record.effect, ActionEffect::Unverifiable);
    assert_eq!(record.actual_delivery, Some(ActualDelivery::Background));
    assert_eq!(record.delivered_count, Some(2));
    for (acknowledged, effect, count) in [
        (0, ActionEffect::Unverifiable, None),
        (1, ActionEffect::Partial, Some(1)),
    ] {
        let stopped = scroll(false, acknowledged).unwrap_err();
        let record = stopped.fault().unwrap().sent.as_ref().unwrap();
        assert_eq!(record.effect, effect);
        assert_eq!(record.actual_delivery, Some(ActualDelivery::Unknown));
        assert_eq!(record.delivered_count, count);
    }
}

pub(crate) struct Aim {
    window: Window,
    element: Option<TokenElement>,
    /// Window-local pixels: the ones the call names, else the element's
    /// centre. A wheel turned anywhere else can move the toplevel instead of
    /// the scroll region.
    point: Option<(f64, f64)>,
    seat: Option<DeliveryRoute>,
}

type Act = Aimed<Native, Scroll, Aim>;

impl Native {
    pub(super) async fn send_scroll(&self, input: Input<Self, Scroll>) -> Sent {
        if input.desktop {
            return self.scroll_screen(input).await;
        }
        let mut act = Aimed::prepare(self, input, Self::scroll_aim, Self::scroll_show).await?;
        if let Attempt::Done(sent) = self.control_scroll(&mut act).await? {
            return Ok(sent);
        }
        act.deliver(self, Self::scroll_front, Self::bg_scroll, Self::fg_scroll)
            .await
    }

    async fn scroll_screen(&self, input: Input<Self, Scroll>) -> Result<DeliveryOutcome, Refusal> {
        let (x, y) = input.point.unwrap_or_default();
        let at = (x.round() as i32, y.round() as i32);
        let Scroll {
            direction,
            by,
            amount,
        } = input.action;
        let ticks = wheel_ticks(amount, by, page_detents());
        let space = desktop_input_space().await?;
        if input.call.named_cursor().is_some() {
            let id = cursor::key(&input.call);
            let (x, y) = space.to_layout(at.0, at.1);
            cursor::reveal(&self.state, &id, f64::from(x), f64::from(y), false);
        }
        let budget = foreground_budget(ticks as usize);
        let sent = spawn_blocking_bounded("desktop scroll", budget, move |req| {
            let direction = direction.as_str();
            crate::desktop::desktop().scroll_desktop(req, &space, at, direction, ticks, amount)
        });
        worked(sent.await)?;
        Ok(on_desktop())
    }

    async fn scroll_aim(&self, input: &Input<Self, Scroll>) -> Result<Aim, Refusal> {
        let element = prove_token_element(input.pid, &input.element).await?;
        let (pid, xid) = (input.pid, input.window_id.unwrap_or_default());
        let seat = seat_input::route(input.call.delivery);
        let point = match input.point {
            // Desktop-frame pixels (from get_desktop_state) against a named
            // window: map into the window-local frame the pipeline expects.
            Some(point) if input.call.desktop_frame => Some(local_point(xid, point).await?),
            Some((x, y)) => {
                // An unsupported native background delivery refuses first:
                // native Wayland may legitimately withhold the screenshot
                // (`surface_identity_unproven`) that the frame needs.
                if seat != Some(Background) {
                    reach::admit_wayland_focus(input.call.delivery, true)?;
                }
                let ratio = screenshot_scale(&self.state, &input.call, pid, Some(xid))?;
                Some((x * ratio, y * ratio))
            }
            None => None,
        };
        Ok(Aim {
            window: Window { pid, id: xid },
            element,
            point,
            seat,
        })
    }

    async fn scroll_show(&self, act: &Act) {
        let aim = &act.aim;
        if act.input.call.named_cursor().is_none() {
            return;
        }
        let Window { pid, id: xid } = aim.window;
        let (element, point) = (aim.element.clone(), aim.point);
        let target = spawn_blocking(move || {
            cursor::keyboard_target(pid, xid, element.as_ref(), point)
                .or_else(|| cursor::keyboard_window_center(xid))
        });
        if let Ok(Some((x, y))) = target.await {
            let id = cursor::key(&act.input.call);
            OVERLAY.send(&id, OverlayCommand::PinAbove(xid));
            cursor::reveal(&self.state, &id, x, y, false);
        }
    }

    fn scroll_front(&self, act: &Act) -> Option<Front> {
        if act.aim.seat.is_some() || is_inject_mode() {
            return None;
        }
        let Scroll { by, amount, .. } = act.input.action;
        let budget = foreground_budget(wheel_ticks(amount, by, page_detents()) as usize);
        let mode = session_policy().gesture;
        Some(Front::new(
            act.aim.window,
            ForegroundOptions::pointer(),
            mode,
            budget,
        ))
    }
}

impl Native {
    /// The element's own scroll actions. The raw pointer and wheel need the
    /// element's place and a toolkit that takes them.
    async fn control_scroll(&self, act: &mut Act) -> Result<Attempt, Refusal> {
        let (pid, xid, delivery) = (
            act.aim.window.pid,
            act.aim.window.id,
            act.input.call.delivery,
        );
        let scroll = &act.input.action;
        // WebKitGTK acknowledges the AT-SPI scroll action without moving
        // the DOM scroller. On native Wayland, use a real compositor wheel
        // event at the resolved element instead of reporting a silent
        // success. Other AX targets keep their semantic route before any
        // coordinate-based compositor fallback.
        let acts = !(is_wayland() && is_webkitgtk_embedder(pid));
        if let Some(element) = act.aim.element.clone().filter(|_| acts) {
            let index = element.index;
            let (direction, amount, by) = (scroll.direction.as_str(), scroll.amount, scroll.by);
            let sent = spawn_blocking(move || {
                crate::atspi::scroll_token(pid, &element, direction, amount, by)
            });
            match sent.await {
                Ok(Ok(progress)) => return atspi_scroll(progress, delivery).map(Attempt::Done),
                // The observed element is gone: nothing was scrolled.
                Ok(Err(error)) => stale_element(index, &error).map_or(Ok(()), Err)?,
                Err(error) => {
                    let stopped = ScrollProgress {
                        acknowledged: 0,
                        complete: false,
                        detail: Some(error.to_string()),
                    };
                    return atspi_scroll(stopped, delivery).map(Attempt::Done);
                }
            }
        }
        if act.aim.seat != Some(Background) {
            reach::admit_chromium(pid, delivery)?;
        }
        if act.aim.seat.is_none() {
            reach::admit_wayland_focus(delivery, act.aim.point.is_some())?;
            if !is_wayland() {
                reach::admit_webkit_pointer(pid, delivery)?;
                reach::admit_synthetic_pointer(pid, delivery)?;
            }
        }
        if let (None, Some(element)) = (act.aim.point, act.aim.element.clone()) {
            let place = spawn_blocking(move || element_local_center(pid, &element, xid));
            act.aim.point = Some(worked(place.await)?);
        }
        Ok(Attempt::Fallback)
    }

    async fn bg_scroll(&self, act: Act) -> Result<DeliveryOutcome, Refusal> {
        let (window, point, call) = (act.aim.window, act.aim.point, act.input.call);
        let Window { pid, id: xid } = window;
        let Scroll {
            direction,
            by,
            amount,
        } = act.input.action;
        if let Some(route) = act.aim.seat {
            let scroll = agent_seat::Input::scroll(point, direction.as_str(), amount, by)
                .map_err(|error| seat_input::refusal(route, error.to_string()))?;
            return seat_input::send(&call, pid, xid, route, scroll).await;
        }
        if let (true, Some((x, y))) = (is_inject_mode(), point) {
            let (direction, amount) = (direction.as_str(), amount as u32);
            let sent = spawn_blocking(move || {
                crate::wayland::inject_scroll(Request::default(), pid, x, y, direction, amount)
            });
            worked(sent.await)?;
            let transport = ActionTransport::LinuxCuaCompositorInject;
            return Ok(DeliveryOutcome::sent(transport, call.delivery));
        }
        if is_wayland() {
            return Err(crate::input::delivery::BackgroundUnavailable::FocusedInputOnly.refusal());
        }
        let cursor_id = cursor::key(&call);
        let sent = spawn_blocking_bounded("scroll", foreground_budget(amount), move |req| {
            let wheel = Wheel {
                pid,
                xid,
                local: point.unwrap_or_default(),
                screen: wheel_place(xid, point).ok(),
                direction,
                amount,
            };
            guarded(req, Some(pid), || wheel.turn(req, &cursor_id))
        });
        let (transport, guard) = worked(sent.await)?;
        Ok(with_focus_guard(behind(transport), guard.as_ref()))
    }

    fn fg_scroll(&self, front: &ForegroundGuard, act: &Act) -> Result<DeliveryOutcome, Refusal> {
        let (xid, point) = (act.aim.window.id, act.aim.point);
        let Scroll {
            direction,
            by,
            amount,
        } = act.input.action;
        let transport = if is_wayland() {
            let point =
                point.map(|(x, y)| window_local_to_output(xid, x.round() as i32, y.round() as i32));
            let point = point.transpose().map_err(input_refusal)?;
            let ticks = wheel_ticks(amount, by, page_detents());
            front
                .run(|req| crate::wayland::scroll_at(req, xid, point, direction.as_str(), ticks))
                .map(|()| ActionTransport::LinuxWaylandVirtualPointer)
        } else {
            front
                .run(|req| {
                    let (x, y) = wheel_place(xid, point)?;
                    let button = wheel_button(direction);
                    crate::input::send_click_xtest_desktop(req, x, y, button, amount)
                })
                .map(|()| ActionTransport::LinuxXTest)
        };
        transport.map(in_front).map_err(input_refusal)
    }
}

/// The screen pixel the wheel turns over: the target's, else the middle of
/// the X11 window.
fn wheel_place(xid: u64, point: Option<(f64, f64)>) -> anyhow::Result<(i32, i32)> {
    let at = point.and_then(|(x, y)| window_local_to_screen(xid, x, y).ok());
    let (x, y) = at.map_or_else(|| window_center(xid), Ok)?;
    Ok((x as i32, y as i32))
}

struct Wheel {
    pid: u32,
    xid: u64,
    local: (f64, f64),
    screen: Option<(i32, i32)>,
    direction: ScrollDirection,
    amount: usize,
}

impl Wheel {
    /// Synthetic Button4-7 XSendEvents are dropped by XInput2 toolkits (GTK
    /// never scrolls). On a real Xorg host, drive a real wheel detent through
    /// the MPX uinput pointer, which libinput turns into the XI2 smooth-scroll
    /// GTK reads, without stealing focus. Falls back to the legacy XSendEvent
    /// Button4-7 path on Xvfb / unsupported servers.
    fn turn(&self, req: Request<'_>, cursor_id: &str) -> anyhow::Result<ActionTransport> {
        use ScrollDirection::{Left, Right, Up};
        let point = self
            .screen
            .filter(|_| crate::input::real_pointer_input_available());
        if let Some((x, y)) = point {
            let amount = self.amount as i32;
            let scroll = VirtualPointerScroll {
                target_window: self.xid,
                x,
                y,
                horizontal: matches!(self.direction, Left | Right),
                // Up and right are positive on the wheel axes.
                ticks: if matches!(self.direction, Up | Right) {
                    amount
                } else {
                    -amount
                },
            };
            match crate::input::send_virtual_pointer_scroll(req, cursor_id, &scroll) {
                Ok(()) => return Ok(ActionTransport::LinuxX11MpxUinput),
                Err(error) if crate::input::is_uinput_unavailable(&error) => return Err(error),
                // GTK, Qt and VCL drop the synthetic Button4-7
                // fallback: report the failed wheel instead of
                // a scroll that moved nothing (#7369).
                Err(error) if synthetic_pointer_is_dropped(self.pid) => {
                    return Err(error.context(
                        "the agent pointer's wheel was not delivered, and this \
                         app drops synthetic wheel events",
                    ))
                }
                Err(error) => tracing::warn!("MPX scroll fell back to XSendEvent: {error}"),
            }
        }
        let (x, y) = (self.local.0 as i32, self.local.1 as i32);
        let button = wheel_button(self.direction);
        crate::input::send_click(req, self.xid, x, y, self.amount, button)
            .map(|()| ActionTransport::LinuxXSendEvent)
    }
}

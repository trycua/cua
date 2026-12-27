// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::{
    backend::Native,
    budget::foreground_budget,
    cursor,
    element::{
        desktop_input_space, input_window, local_point, prove_token_element,
        resolve_element_local_coords, screenshot_scale, window_local_to_screen,
        window_screen_center,
    },
    reach,
    refuse::{desktop_refusal, input_refusal, stale_element, worked},
};
use crate::{
    atspi::{ScrollProgress, TokenElement},
    input::{
        action::spawn_blocking_bounded,
        delivery::{BackgroundUnavailable, DeliveryMode},
        focus_guard::guarded,
        ForegroundOptions, Request, VirtualPointerScroll,
    },
    interaction::{session_policy, with_target_foreground, with_x11_foreground},
    toolkit::{is_webkitgtk_embedder, synthetic_pointer_is_dropped},
    wayland::{
        agent_seat::{self, DeliveryRoute, DeliveryRoute::Background},
        compositor::page_detents,
        is_inject_mode, is_wayland, seat_input, window_local_to_output,
    },
};
use async_trait::async_trait;
use cua_driver_contract::{ScrollBy, ScrollDirection};
use cua_driver_core::{
    action_record::{ActionEffect, ActionTransport, ActualDelivery},
    desktop_state::spawn_blocking,
    os_backend::{DeliveryOutcome, Input, Perform, Refusal, Scroll},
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
    delivery: DeliveryMode,
) -> Result<DeliveryOutcome, Refusal> {
    let count = progress.acknowledged;
    let sent = |mode| {
        let sent = DeliveryOutcome::sent(ActionTransport::LinuxAtSpiAction, mode)
            .detail(format!("AT-SPI acknowledged {count} scroll action(s)"));
        if count > 0 {
            sent.counted(count)
        } else {
            sent
        }
    };
    if progress.complete {
        return Ok(sent(delivery.into()));
    }
    let stopped = sent(ActualDelivery::Unknown);
    let stopped = if count > 0 {
        stopped.effect(ActionEffect::Partial)
    } else {
        stopped
    };
    let why = progress.detail.as_deref().unwrap_or("unknown outcome");
    Err(stopped.lost(format!(
        "the AT-SPI scroll stopped after {count} acknowledged action(s): {why}"
    )))
}

#[cfg(test)]
#[test]
fn atspi_scroll_outcomes_preserve_uncertainty_and_acknowledged_count() {
    use cua_driver_core::os_backend::InputFault;
    let scroll = |complete, acknowledged| {
        let progress = ScrollProgress {
            acknowledged,
            complete,
            detail: None,
        };
        atspi_scroll(progress, DeliveryMode::BackgroundPreferred)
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
        let Some(InputFault::Lost { record, .. }) = stopped.fault() else {
            panic!("{stopped:?}");
        };
        assert_eq!(record.effect, effect);
        assert_eq!(record.actual_delivery, Some(ActualDelivery::Unknown));
        assert_eq!(record.delivered_count, count);
    }
}

/// The window-local centre of the element a wheel event must land over.
async fn element_point(pid: u32, xid: u64, element: TokenElement) -> Result<(f64, f64), Refusal> {
    let index = element.index;
    let place = move || resolve_element_local_coords(pid, &element, Some(xid));
    let place = spawn_blocking(place).await.map_err(Refusal::task)?;
    place.map(|(_, x, y)| (x, y)).map_err(|error| {
        Refusal::failed(format!(
            "Could not resolve scroll element [{index}] coordinates: {error}"
        ))
    })
}

pub(crate) struct Aim {
    pid: u32,
    xid: u64,
    element: Option<TokenElement>,
    /// Window-local pixels of a pixel target.
    pixel: Option<(f64, f64)>,
    seat: Option<DeliveryRoute>,
}

#[async_trait]
impl Perform<Scroll> for Native {
    type Aim = Aim;

    async fn on_screen(&self, input: Input<Self, Scroll>) -> Result<DeliveryOutcome, Refusal> {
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
        sent.await
            .map_err(Refusal::task)?
            .map_err(desktop_refusal)?;
        Ok(DeliveryOutcome::untargeted(if is_wayland() {
            ActionTransport::LinuxWaylandVirtualPointer
        } else {
            ActionTransport::LinuxXTest
        }))
    }

    async fn aim(&self, input: &Input<Self, Scroll>) -> Result<Aim, Refusal> {
        let element = prove_token_element(input.pid, &input.element, "scroll").await?;
        let (pid, xid) = input_window(input.pid, input.window_id).await?;
        let seat = seat_input::route(input.call.delivery);
        let pixel = match input.point {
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
            pid,
            xid,
            element,
            pixel,
            seat,
        })
    }

    async fn show(&self, input: &Input<Self, Scroll>, aim: &Aim) {
        if input.call.named_cursor().is_none() {
            return;
        }
        let (pid, xid, element, pixel) = (aim.pid, aim.xid, aim.element.clone(), aim.pixel);
        let target = spawn_blocking(move || {
            cursor::keyboard_target(pid, xid, element.as_ref(), pixel)
                .or_else(|| cursor::keyboard_window_center(xid))
        });
        if let Ok(Some((x, y))) = target.await {
            let id = cursor::key(&input.call);
            OVERLAY.send(&id, OverlayCommand::PinAbove(xid));
            cursor::reveal(&self.state, &id, x, y, false);
        }
    }

    async fn behind(
        &self,
        input: Input<Self, Scroll>,
        aim: Aim,
    ) -> Result<DeliveryOutcome, Refusal> {
        let (pid, delivery) = (aim.pid, input.call.delivery);
        if let Some(answer) = by_accessibility(&input.action, &aim, delivery).await {
            return answer;
        }
        // The AT-SPI element route above is focus-free, as click's is; the
        // Chromium refusal guards only the raw pointer and wheel input below.
        if aim.seat != Some(Background) {
            reach::admit_chromium(pid, delivery)?;
        }
        if let Some(route) = aim.seat {
            return seat_scroll(input, aim, route).await;
        }
        if is_inject_mode() {
            return injected_scroll(input.action, aim, delivery).await;
        }
        if is_wayland() {
            reach::admit_wayland_focus(delivery, false)?;
            return wayland_scroll(input.action, aim).await;
        }
        reach::admit_webkit_pointer(pid, delivery)?;
        reach::admit_synthetic_pointer(pid, delivery)?;
        x11_scroll(input, aim).await
    }

    async fn in_front(
        &self,
        input: Input<Self, Scroll>,
        aim: Aim,
    ) -> Result<DeliveryOutcome, Refusal> {
        self.behind(input, aim).await
    }
}

/// The element's own scroll actions, or `None` when it has none.
async fn by_accessibility(
    scroll: &Scroll,
    aim: &Aim,
    delivery: DeliveryMode,
) -> Option<Result<DeliveryOutcome, Refusal>> {
    let element = aim.element.clone()?;
    let (pid, index) = (aim.pid, element.index);
    // WebKitGTK acknowledges the AT-SPI scroll action without moving
    // the DOM scroller. On native Wayland, use a real compositor wheel
    // event at the resolved element instead of reporting a silent
    // success. Other AX targets keep their semantic route before any
    // coordinate-based compositor fallback.
    if is_wayland() && is_webkitgtk_embedder(pid) {
        return None;
    }
    let (direction, amount, by) = (scroll.direction.as_str(), scroll.amount, scroll.by);
    let sent =
        spawn_blocking(move || crate::atspi::scroll_token(pid, &element, direction, amount, by));
    match sent.await {
        Ok(Ok(progress)) => Some(atspi_scroll(progress, delivery)),
        // The observed element is gone: nothing was scrolled.
        Ok(Err(error)) => stale_element("scroll", index, &error).map(Err),
        Err(error) => {
            let stopped = ScrollProgress {
                acknowledged: 0,
                complete: false,
                detail: Some(error.to_string()),
            };
            Some(atspi_scroll(stopped, delivery))
        }
    }
}

/// `by: "page"` is the documented 3-detent approximation, not an exact
/// viewport; large requests become several wheel packets.
async fn seat_scroll(
    input: Input<Native, Scroll>,
    aim: Aim,
    route: DeliveryRoute,
) -> Result<DeliveryOutcome, Refusal> {
    let Aim {
        pid,
        xid,
        element,
        pixel,
        ..
    } = aim;
    if input.window_id.is_none() {
        return Err(seat_input::refusal(
            route,
            "an exact window_id or window-bound element token is required",
        ));
    }
    let Scroll {
        direction,
        by,
        amount,
    } = input.action;
    let direction = direction.as_str();
    let locate = move || match element {
        Some(element) => {
            resolve_element_local_coords(pid, &element, Some(xid)).map(|(_, x, y)| Some((x, y)))
        }
        None => Ok(pixel),
    };
    if route == Background {
        let scroll = move || agent_seat::Input::scroll(locate()?, direction, amount, by);
        return seat_input::send(&input.call, pid, xid, route, scroll).await;
    }
    let Ok(Ok(point)) = spawn_blocking(locate).await else {
        return Err(seat_input::refusal(
            route,
            "could not resolve exact element coordinates",
        ));
    };
    let scroll = agent_seat::Input::scroll(point, direction, amount, by)
        .map_err(|error| seat_input::refusal(route, error.to_string()))?;
    seat_input::send(&input.call, pid, xid, route, move || Ok(scroll)).await
}

async fn injected_scroll(
    scroll: Scroll,
    aim: Aim,
    delivery: DeliveryMode,
) -> Result<DeliveryOutcome, Refusal> {
    let Some((x, y)) = aim.pixel else {
        return Err(BackgroundUnavailable::FocusedInputOnly.refusal());
    };
    let (direction, amount) = (scroll.direction.as_str(), scroll.amount as u32);
    let sent = spawn_blocking(move || {
        crate::wayland::inject_scroll(Request::default(), aim.pid, x, y, direction, amount)
    });
    worked(sent.await)?;
    let transport = ActionTransport::LinuxCuaCompositorInject;
    Ok(DeliveryOutcome::sent(transport, delivery))
}

async fn wayland_scroll(scroll: Scroll, aim: Aim) -> Result<DeliveryOutcome, Refusal> {
    let (pid, xid) = (aim.pid, aim.xid);
    let local = match (aim.pixel, aim.element) {
        (None, Some(element)) => Some(element_point(pid, xid, element).await?),
        (point, _) => point,
    };
    let on_output = |(x, y): (f64, f64)| {
        window_local_to_output(xid, x.round() as i32, y.round() as i32).map_err(input_refusal)
    };
    let point = local.map(on_output).transpose()?;
    let ticks = wheel_ticks(scroll.amount, scroll.by, page_detents());
    let direction = scroll.direction.as_str();
    let budget = foreground_budget(ticks as usize);
    let sent = spawn_blocking_bounded("scroll", budget, move |req| {
        with_target_foreground(req, pid, xid, session_policy().gesture, |req| {
            crate::wayland::scroll_at(req, xid, point, direction, ticks)
        })
    });
    worked(sent.await)?;
    let transport = ActionTransport::LinuxWaylandVirtualPointer;
    Ok(DeliveryOutcome::sent(transport, ActualDelivery::Foreground))
}

async fn x11_scroll(input: Input<Native, Scroll>, aim: Aim) -> Result<DeliveryOutcome, Refusal> {
    let (pid, xid, delivery) = (aim.pid, aim.xid, input.call.delivery);
    let Scroll {
        direction, amount, ..
    } = input.action;
    // An element-addressed scroll must land over the element. The old
    // fallback used (0, 0) in the window, which can report success while
    // Chromium/GTK routes the wheel to the toplevel instead of the
    // requested scroll region.
    let local = match aim.element {
        Some(element) => Some(element_point(pid, xid, element).await?),
        None => aim.pixel,
    };
    let cursor_id = cursor::key(&input.call);
    let budget = foreground_budget(amount);
    let sent = spawn_blocking_bounded("scroll", budget, move |req| {
        let screen = local.and_then(|(x, y)| window_local_to_screen(xid, x, y).ok());
        let screen = screen
            .map(|(x, y)| (x as i32, y as i32))
            .or_else(|| window_screen_center(xid).ok());
        if delivery.is_foreground() {
            // For surfaces that only route wheel events to the active window.
            let (x, y) = screen
                .ok_or_else(|| anyhow::anyhow!("could not resolve foreground scroll point"))?;
            let (opts, mode) = (ForegroundOptions::pointer(), session_policy().gesture);
            let button = wheel_button(direction);
            return with_x11_foreground(req, xid, opts, mode, |req| {
                crate::input::send_click_xtest_desktop(req, x, y, button, amount)
            })
            .map(drop);
        }
        let wheel = Wheel {
            pid,
            xid,
            local: local.unwrap_or_default(),
            screen,
            direction,
            amount,
        };
        guarded(req, Some(pid), || wheel.turn(req, &cursor_id)).map(drop)
    });
    worked(sent.await)?;
    // One transport for both modes: a background wheel does not say
    // whether it fell back to synthetic events.
    Ok(DeliveryOutcome::sent(ActionTransport::LinuxXTest, delivery))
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
    fn turn(&self, req: Request<'_>, cursor_id: &str) -> anyhow::Result<()> {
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
                Ok(()) => return Ok(()),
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
    }
}

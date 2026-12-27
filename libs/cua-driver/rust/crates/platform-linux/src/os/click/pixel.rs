// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A click at a point of a window.

use super::{click_may_have_landed, click_refusal, naming_focused_cell, rounded, wayland, Press};
use crate::{
    atspi::{input_may_have_landed, perform_action_at_point_in, perform_action_at_screen_point},
    capture_action_frame::{admit_window_click, preview_window_click},
    input::{
        action::spawn_blocking_bounded, delivery::BackgroundUnavailable, focus_guard::guarded,
        real_pointer_input_available, Request,
    },
    os::{
        backend::Native,
        budget::foreground_budget,
        cursor,
        element::{local_point, screen_point, screenshot_scale, window_local_to_screen},
        reach,
        refuse::{at_pixel, input_refusal},
        sent::{with_focus_guard, PointerRoute},
    },
    registry::ToolState,
    wayland::{
        agent_seat::DeliveryRoute::{self, Background},
        click_window, is_wayland, seat_input, window_local_to_output, AimedPoint,
    },
};
use cua_driver_core::{
    action_record::ActionTransport,
    desktop_state::spawn_blocking,
    os_backend::{BadArgument, Click, DeliveryOutcome, Input, InputFault, Refusal},
};
use cursor_overlay::{OverlayCommand, OVERLAY};

pub(crate) struct Aim {
    xid: u64,
    press: Press,
    /// In the window's own pixels.
    local: (f64, f64),
    screen: Option<(f64, f64)>,
    way: Way,
}

enum Way {
    Seat(DeliveryRoute),
    Wayland(AimedPoint),
    X11 {
        /// Chromium drops background pointer events, but the accessibility
        /// action of the control under a plain left click still lands.
        accessible_only: bool,
    },
}

pub(super) async fn aim(
    os: &Native,
    input: &Input<Native, Click>,
    press: Press,
    seat: Option<DeliveryRoute>,
) -> Result<Aim, Refusal> {
    let (call, pid) = (&input.call, input.pid);
    let (Some(xid), Some(point)) = (input.window_id, input.point) else {
        return Err(BadArgument::ElementOrPointRequired { tool: "click" }.into());
    };
    if call.capture_id.is_some() && call.desktop_frame {
        return Err(BadArgument::CaptureWithDesktopFrame.into());
    }
    let wayland = is_wayland();
    let mut accessible_only = false;
    if seat != Some(Background) {
        let chromium = reach::admit_chromium(pid, call.delivery);
        accessible_only = chromium.is_err() && !wayland && press.plain_left();
        if !accessible_only {
            chromium?;
        }
        if wayland && press.modified() {
            return Err(wayland::unmodified_only("coordinate"));
        }
        // Before the frame is asked for: native Wayland may legitimately
        // withhold the screenshot it needs.
        reach::admit_wayland_focus(call.delivery, true)?;
    }
    let local = if call.desktop_frame {
        local_point(xid, point).await?
    } else if let Some(capture) = call.capture_id.as_deref() {
        // A click that may still find no accessible control must not spend
        // the one-shot capture: the foreground retry reuses it.
        let admit = if accessible_only {
            preview_window_click
        } else {
            admit_window_click
        };
        let service = &os.state.capture_service;
        admit(service, call, capture, pid, xid, point.0, point.1)
            .map_err(|error| InputFault::capture(&error))?
    } else {
        let scale = screenshot_scale(&os.state, call, pid, Some(xid))?;
        (point.0 * scale, point.1 * scale)
    };
    let (screen, way) = if wayland {
        let (x, y) = rounded(local);
        let aimed = window_local_to_output(xid, x, y).map_err(input_refusal)?;
        let screen = (f64::from(aimed.point.0), f64::from(aimed.point.1));
        (Some(screen), seat.map_or(Way::Wayland(aimed), Way::Seat))
    } else {
        (screen_point(xid, local).await, Way::X11 { accessible_only })
    };
    Ok(Aim {
        xid,
        press,
        local,
        screen,
        way,
    })
}

impl Aim {
    pub(super) fn show(&self, state: &ToolState, cursor_id: &str) {
        OVERLAY.send(cursor_id, OverlayCommand::PinAbove(self.xid));
        if let Some((x, y)) = self.screen {
            cursor::reveal(state, cursor_id, x, y, true);
        }
    }

    pub(super) async fn click(
        self,
        os: &Native,
        input: Input<Native, Click>,
    ) -> Result<DeliveryOutcome, Refusal> {
        let (pid, screen) = (input.pid, self.screen.map(rounded));
        let window = (self.local.0 as i32, self.local.1 as i32);
        let sent = match self.way {
            Way::Seat(route) => return self.by_seat(&input, route).await,
            Way::Wayland(aimed) => self.by_wayland(&input, aimed).await,
            Way::X11 { .. } if input.call.delivery.is_foreground() => {
                let (xid, (x, y)) = (self.xid, window);
                let place = move || window_local_to_screen(xid, f64::from(x), f64::from(y));
                self.press.in_front(xid, place).await
            }
            Way::X11 { accessible_only } => {
                self.behind_x11(os, &input, window, accessible_only).await
            }
        };
        let sent = match sent {
            Ok(sent) => Ok(naming_focused_cell(sent, pid).await),
            refused => refused,
        };
        at_pixel(sent, window, screen)
    }

    /// The accessibility action of the control under a background left click.
    /// `None` when nothing was sent.
    async fn by_accessibility(
        &self,
        input: &Input<Native, Click>,
    ) -> Option<Result<DeliveryOutcome, Refusal>> {
        if input.call.delivery.is_foreground() || !self.press.plain_left() {
            return None;
        }
        let ((x, y), pid, xid) = (rounded(self.screen?), input.pid, self.xid);
        let act = move || perform_action_at_screen_point(Request::default(), pid, xid, x, y);
        match spawn_blocking(act).await {
            Ok(Ok(Some(_))) => Some(Ok(DeliveryOutcome::sent(
                ActionTransport::LinuxAtSpiAction,
                input.call.delivery,
            ))),
            // Sent and failed: a pointer click would click twice.
            Ok(Err(error)) if input_may_have_landed(&error) => {
                Some(Err(click_may_have_landed(&error)))
            }
            _ => None,
        }
    }

    async fn by_seat(
        &self,
        input: &Input<Native, Click>,
        route: DeliveryRoute,
    ) -> Result<DeliveryOutcome, Refusal> {
        if let Some(answer) = self.by_accessibility(input).await {
            return answer;
        }
        let click = self.press.by_seat(self.local);
        seat_input::send_action(&input.call, input.pid, self.xid, route, click).await
    }

    async fn by_wayland(
        &self,
        input: &Input<Native, Click>,
        aimed: AimedPoint,
    ) -> Result<DeliveryOutcome, Refusal> {
        if let Some(answer) = self.by_accessibility(input).await {
            return answer;
        }
        let (pid, xid, local) = (input.pid, self.xid, self.local);
        let (count, button) = (self.press.count as u32, self.press.button);
        let sent = spawn_blocking_bounded("click", foreground_budget(0), move |req| {
            click_window(req, pid, xid, local, || Ok(aimed), count, button)
        });
        let sent = sent.await.map_err(Refusal::task)?;
        let transport = sent.map_err(input_refusal)?;
        Ok(DeliveryOutcome::sent(transport, input.call.delivery))
    }

    /// In order: the action of the control at the point, the agent's own
    /// pointer, and a synthetic event for the toolkits that take one.
    async fn behind_x11(
        &self,
        os: &Native,
        input: &Input<Native, Click>,
        at: (i32, i32),
        accessible_only: bool,
    ) -> Result<DeliveryOutcome, Refusal> {
        let (call, pid, xid) = (&input.call, input.pid, self.xid);
        let (press, cursor_id) = (self.press.clone(), cursor::key(call));
        let click = move |req: Request<'_>| {
            let real_pointer = !accessible_only && real_pointer_input_available();
            if press.plain_left() {
                // An entry, spin button or cell needs a press to take the
                // focus for a following type_text, so its action is no click.
                let skip_focus_roles = accessible_only || real_pointer;
                let (x, y) = at;
                match perform_action_at_point_in(req, pid, xid, x, y, skip_focus_roles) {
                    Ok(Some(hit)) => return Ok(Some(PointerRoute::Atspi(hit))),
                    // A pointer fallback could click twice after a send.
                    Err(error) if input_may_have_landed(&error) => return Err(error),
                    _ => {}
                }
            }
            if accessible_only || press.is_dropped_by(pid, real_pointer) {
                return Ok(None);
            }
            press.behind(req, &cursor_id, xid, at).map(Some)
        };
        // Whatever the click opens may take the focus: guard and restore.
        let sent = spawn_blocking_bounded("click", foreground_budget(0), move |req| {
            guarded(req, Some(pid), || click(req))
        })
        .await;
        let refused = matches!(&sent, Ok(Ok((None, _))));
        if let Some(capture) = call
            .capture_id
            .as_deref()
            .filter(|_| accessible_only && !refused)
        {
            // Sent, or failed after it was sent: the capture is spent now.
            let (x, y) = input.point.unwrap_or_default();
            let service = &os.state.capture_service;
            let _ = admit_window_click(service, call, capture, pid, xid, x, y);
        }
        match sent.map_err(Refusal::task)?.map_err(click_refusal)? {
            (Some(route), guard) => {
                let sent = route.outcome(call.delivery);
                Ok(with_focus_guard(sent, guard.as_ref()))
            }
            (None, _) => Err(if accessible_only {
                BackgroundUnavailable::ChromiumInput.refusal()
            } else {
                BackgroundUnavailable::SyntheticPointerDropped.refusal()
            }),
        }
    }
}

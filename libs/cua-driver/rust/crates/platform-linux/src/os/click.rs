// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Button presses. A window that keeps to the background gets its control's
//! own accessibility action first, then the agent's own pointer.

mod element;
mod pixel;
mod wayland;

use super::{
    backend::Native,
    budget::foreground_budget,
    cursor,
    element::{desktop_input_space, parse_mouse_button},
    reach,
    refuse::{click_may_have_landed, desktop_refusal, input_refusal, worked},
    sent::{with_foreground_report, x11_pixel_click_no_focus_steal, PointerRoute},
};
use crate::{
    capture_action_frame::admit_desktop_click,
    input::{action::spawn_blocking_bounded, delivery::DeliveryMode, ForegroundOptions, Request},
    interaction::{session_policy, with_x11_foreground},
    toolkit::synthetic_pointer_is_dropped,
    wayland::{
        agent_seat::{
            Action,
            DeliveryRoute::{self, Background, Foreground},
        },
        is_wayland, seat_input,
    },
};
use anyhow::Result;
use async_trait::async_trait;
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery, EvidenceKind},
    desktop_state::spawn_blocking,
    os_backend::{Click, DeliveryOutcome, Input, InputFault, Perform, Refusal},
};

/// Which button, how often, and with what held down.
#[derive(Clone)]
struct Press {
    button: u8,
    count: usize,
    modifiers: Vec<String>,
}

impl Press {
    fn of(click: &Click) -> Self {
        Self {
            button: parse_mouse_button(&click.button),
            count: click.count,
            modifiers: click.modifiers.clone(),
        }
    }

    /// An accessibility action carries no button, count or modifier.
    fn plain_left(&self) -> bool {
        self.button == 1 && self.count == 1 && self.modifiers.is_empty()
    }

    fn modified(&self) -> bool {
        !self.modifiers.is_empty()
    }

    fn held(&self) -> Vec<&str> {
        self.modifiers.iter().map(String::as_str).collect()
    }

    fn by_seat(&self, (x, y): (f64, f64)) -> Action {
        Action::Click {
            x,
            y,
            button: u32::from(self.button),
            count: self.count,
        }
    }

    /// Modified clicks always go out as `XSendEvent`, even when the agent has
    /// a pointer of its own.
    fn is_dropped_by(&self, pid: u32, real_pointer: bool) -> bool {
        (!real_pointer || self.modified()) && synthetic_pointer_is_dropped(pid)
    }

    /// Press at a window-local point of an X11 window without its focus.
    fn behind(
        &self,
        req: Request<'_>,
        cursor_id: &str,
        xid: u64,
        (x, y): (i32, i32),
    ) -> Result<PointerRoute> {
        if !self.modified() {
            return x11_pixel_click_no_focus_steal(
                req,
                cursor_id,
                xid,
                (x, y),
                self.button,
                self.count,
            );
        }
        let held = self.held();
        crate::input::send_click_with_modifiers(req, xid, x, y, self.count, self.button, &held)
            .map(|()| PointerRoute::Synthetic)
    }

    /// Activate the X11 window and press with the user's own pointer. GTK, Qt,
    /// Chromium and Firefox drop synthetic button events, and a headless X
    /// server has no agent pointer; XTest is real input to all of them and
    /// gives the widget the keyboard focus.
    async fn in_front(
        self,
        xid: u64,
        place: impl FnOnce() -> Result<(f64, f64)> + Send + 'static,
    ) -> Result<DeliveryOutcome, Refusal> {
        let sent = spawn_blocking_bounded("foreground click", foreground_budget(0), move |req| {
            let (options, policy) = (ForegroundOptions::pointer(), session_policy().click);
            with_x11_foreground(req, xid, options, policy, |req| {
                let (x, y) = rounded(place()?);
                crate::input::send_click_xtest_desktop_with_modifiers(
                    req,
                    x,
                    y,
                    self.button,
                    self.count,
                    &self.held(),
                )
            })
        });
        let ((), report) = worked(sent.await)?;
        let sent = DeliveryOutcome::sent(ActionTransport::LinuxXTest, ActualDelivery::Foreground);
        Ok(with_foreground_report(sent, &report))
    }
}

fn rounded((x, y): (f64, f64)) -> (i32, i32) {
    (x.round() as i32, y.round() as i32)
}

/// A sent action that failed may have clicked; everything else sent nothing.
fn click_refusal(error: anyhow::Error) -> Refusal {
    if crate::atspi::input_may_have_landed(&error) {
        return click_may_have_landed(&error);
    }
    input_refusal(error)
}

/// A compositor's seat holds no modifier while it clicks.
fn admit_seat(route: DeliveryRoute, press: &Press) -> Result<(), Refusal> {
    if !press.modified() {
        return Ok(());
    }
    let detail = match route {
        Foreground => "modified clicks are unsupported",
        Background => "modified clicks are unsupported by isolated input",
    };
    Err(seat_input::refusal(route, detail))
}

/// After a pointer press: name the grid cell that holds the widget focus now
/// (LibreOffice reports "D2"), so a one-row miss shows in the click result
/// instead of after six typed values. Read from the focus-event log only,
/// so it costs nothing when the press did not land on a grid.
async fn naming_focused_cell(outcome: DeliveryOutcome, pid: u32) -> DeliveryOutcome {
    let focused = spawn_blocking(move || crate::atspi::focused_control(pid)).await;
    let Ok(Some((role, name))) = focused else {
        return outcome;
    };
    if !role.to_ascii_lowercase().contains("cell") || name.trim().is_empty() {
        return outcome;
    }
    outcome.evidence(
        EvidenceKind::NativeApiResult,
        format!("the accessible holding the focus after the press is {role} \"{name}\""),
    )
}

pub(crate) enum Aim {
    Element(element::Aim),
    Pixel(pixel::Aim),
}

#[async_trait]
impl Perform<Click> for Native {
    type Aim = Aim;

    async fn on_screen(&self, input: Input<Self, Click>) -> Result<DeliveryOutcome, Refusal> {
        let (press, call) = (Press::of(&input.action), &input.call);
        let (x, y) = input.point.unwrap_or_default();
        let wayland = is_wayland();
        if press.modified() {
            if wayland {
                return Err(wayland::unmodified_only("desktop"));
            }
            reach::admit_desktop_keys().await?;
        }
        let space = desktop_input_space().await.map_err(desktop_refusal)?;
        let point = match call.capture_id.as_deref() {
            Some(capture) => admit_desktop_click(&self.state.capture_service, call, capture, x, y)
                .map_err(|error| InputFault::capture(&error))?,
            None => (x, y),
        };
        let at = rounded(point);
        // The overlay draws in layout coordinates, like the input below.
        let (x, y) = space.to_layout(at.0, at.1);
        let (x, y) = (f64::from(x), f64::from(y));
        let id = cursor::key(call);
        cursor::reveal(&self.state, &id, x, y, false);
        let sent = spawn_blocking_bounded("desktop click", foreground_budget(0), move |req| {
            let (n, button) = (press.count, press.button);
            crate::desktop::desktop().click_desktop(req, &space, at, n, button, &press.held())
        });
        sent.await
            .map_err(Refusal::task)?
            .map_err(desktop_refusal)?;
        self.state.cursor_registry.click(&id, x, y);
        Ok(DeliveryOutcome::untargeted(if wayland {
            ActionTransport::LinuxWaylandVirtualPointer
        } else {
            ActionTransport::LinuxXTest
        }))
    }

    async fn aim(&self, input: &Input<Self, Click>) -> Result<Aim, Refusal> {
        let press = Press::of(&input.action);
        let delivery: DeliveryMode = input.call.delivery;
        let xid = input.window_id.unwrap_or_default();
        if delivery.is_foreground() && press.modified() {
            reach::admit_keys(input.pid, xid).await?;
        }
        let seat = seat_input::route(delivery);
        if let Some(route) = seat {
            admit_seat(route, &press)?;
        }
        Ok(match element::aim(input, &press, seat).await? {
            Some(aim) => Aim::Element(aim),
            None => Aim::Pixel(pixel::aim(self, input, press, seat).await?),
        })
    }

    async fn show(&self, input: &Input<Self, Click>, aim: &Aim) {
        let id = cursor::key(&input.call);
        match aim {
            Aim::Element(aim) => aim.show(&self.state, &id),
            Aim::Pixel(aim) => aim.show(&self.state, &id),
        }
    }

    async fn behind(
        &self,
        input: Input<Self, Click>,
        aim: Aim,
    ) -> Result<DeliveryOutcome, Refusal> {
        match aim {
            Aim::Element(aim) => aim.click(input).await,
            Aim::Pixel(aim) => aim.click(self, input).await,
        }
    }

    async fn in_front(
        &self,
        input: Input<Self, Click>,
        aim: Aim,
    ) -> Result<DeliveryOutcome, Refusal> {
        self.behind(input, aim).await
    }
}

#[cfg(test)]
#[test]
fn an_accessibility_action_only_replaces_a_plain_left_click() {
    let plain = |button, count, held: &[&str]| {
        let modifiers = held.iter().map(|key| key.to_string()).collect();
        let press = Press {
            button,
            count,
            modifiers,
        };
        press.plain_left()
    };
    assert!(plain(1, 1, &[]));
    for (button, count) in [(2, 1), (3, 1), (1, 0), (1, 2), (1, 3), (2, 2), (3, 3)] {
        assert!(!plain(button, count, &[]));
    }
    assert!(!plain(1, 1, &["ctrl"]));
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Button presses. A window that keeps to the background gets its control's
//! own accessibility action first, then the agent's own pointer.

mod element;
mod wayland;

use super::{
    budget::foreground_budget,
    cursor,
    element::{
        checked_local_center, desktop_input_space, element_local_center, local_point,
        parse_mouse_button, prove_token_element, refuse_if_disabled, rounded, screen_point,
        screenshot_scale, window_local_to_screen,
    },
    reach,
    refuse::{
        at_pixel, element_refusal, input_refusal, invalid, may_have_landed,
        note_action_still_running, unmodified_only, worked,
    },
    sent::{background_click, behind, held, hit_outcome, in_front},
    Native,
};
use crate::{
    atspi::{
        input_may_have_landed, perform_action_at_point_in, perform_action_at_screen_point,
        TokenElement,
    },
    input::{
        action::spawn_blocking_bounded,
        delivery::{BackgroundUnavailable, DeliveryMode},
        focus_guard::guarded,
        focus_report::with_focus_guard,
        real_pointer_input_available, ForegroundOptions, Request,
    },
    interaction::{session_policy, ForegroundGuard, Front},
    registry::State,
    toolkit::synthetic_pointer_is_dropped,
    wayland::{
        agent_seat::{execute, Action, DeliveryRoute},
        click_focused, inject_click, is_inject_mode, is_wayland, seat_input, AimedPoint,
    },
};
use anyhow::Result;
use cua_driver_core::os::{Button, Sent, WindowTarget};
use cua_driver_core::{
    action_record::{ActionTransport, EvidenceKind},
    desktop_state::{spawn_blocking, Dispatch, Window},
    os::{Aimed, Attempt, Click, DeliveryOutcome, Input, Refusal},
};
use cursor_overlay::{OverlayCommand, OVERLAY};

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

    fn tries_atspi(&self, delivery: DeliveryMode) -> bool {
        !delivery.is_foreground() && self.plain_left()
    }

    fn modified(&self) -> bool {
        !self.modifiers.is_empty()
    }

    /// Modified clicks always go out as `XSendEvent`, even when the agent has
    /// a pointer of its own.
    fn is_dropped_by(&self, pid: u32) -> bool {
        (self.modified() || !real_pointer_input_available()) && synthetic_pointer_is_dropped(pid)
    }

    /// Press at a window-local point of an X11 window without its focus.
    fn behind(
        &self,
        req: Request<'_>,
        cursor_id: &str,
        xid: u64,
        (x, y): (i32, i32),
    ) -> Result<DeliveryOutcome> {
        if !self.modified() {
            return background_click(req, cursor_id, xid, (x, y), self.button, self.count);
        }
        let held = held(&self.modifiers);
        crate::input::send_click_with_modifiers(req, xid, x, y, self.count, self.button, &held)
            .map(|()| behind(ActionTransport::LinuxXSendEvent))
    }
}

/// After a pointer press: name the grid cell that holds the widget focus now
/// (LibreOffice reports "D2"), so a one-row miss shows in the click result
/// instead of after six typed values. Read from the focus-event log only,
/// so it costs nothing when the press did not land on a grid.
fn naming_focused_cell(outcome: DeliveryOutcome, pid: u32) -> DeliveryOutcome {
    match crate::atspi::focused_control(pid) {
        Some((role, name))
            if role.to_ascii_lowercase().contains("cell") && !name.trim().is_empty() =>
        {
            let seen = format!("{role} \"{name}\" has the focus after the press");
            outcome.evidence(EvidenceKind::NativeApiResult, seen)
        }
        _ => outcome,
    }
}

#[derive(Clone)]
pub(crate) struct Aim {
    xid: u64,
    press: Press,
    seat: Option<DeliveryRoute>,
    /// Where the press goes, on the screen. `None` when nobody can say.
    screen: Option<(f64, f64)>,
    reported_screen: Option<(f64, f64)>,
    target: Target,
    /// Native Wayland: the point its own pointer presses.
    output: Option<AimedPoint>,
}

#[derive(Clone)]
enum Target {
    Element {
        token: Box<TokenElement>,
        way: element::Way,
    },
    Pixel {
        /// In the window's own pixels.
        local: (f64, f64),
        /// Chromium drops background pointer events, but the accessibility
        /// action of the control under a plain left click still lands.
        accessible_only: bool,
    },
}

impl Aim {
    fn show(&self, state: &State, cursor_id: &str) {
        if let Some((x, y)) = self.screen {
            OVERLAY.send(cursor_id, OverlayCommand::PinAbove(self.xid));
            cursor::reveal(state, cursor_id, x, y, true);
        }
    }

    /// The press in the pixels of its window. An element is asked where it is
    /// now, and `checked` holds the answer to the window.
    fn local(&self, pid: u32, checked: bool) -> Result<(f64, f64)> {
        match &self.target {
            Target::Pixel { local, .. } => Ok(*local),
            Target::Element { token, .. } if checked => checked_local_center(pid, token, self.xid),
            Target::Element { token, .. } => element_local_center(pid, token, self.xid),
        }
    }

    /// The pixel a pixel click was aimed at, beside its answer.
    fn located(&self, sent: Result<DeliveryOutcome, Refusal>) -> Result<DeliveryOutcome, Refusal> {
        match self.target {
            Target::Pixel { local, .. } => {
                at_pixel(sent, rounded(local), self.reported_screen.map(rounded))
            }
            Target::Element { .. } => sent,
        }
    }
}

type Act = Aimed<Native, Click, Aim>;

impl Native {
    pub(super) async fn send_click(&self, input: Input<Self, Click>) -> Sent {
        if input.desktop {
            return self.click_screen(input).await;
        }
        let mut act = Aimed::prepare(self, input, Self::click_aim, Self::click_show).await?;
        if let Attempt::Done(sent) = self.control_press(&mut act).await? {
            return Ok(sent);
        }
        act.deliver(self, Self::click_front, Self::bg_pointer, Self::fg_pointer)
            .await
    }

    async fn click_screen(&self, input: Input<Self, Click>) -> Result<DeliveryOutcome, Refusal> {
        let (press, call) = (Press::of(&input.action), &input.call);
        let wayland = is_wayland();
        if press.modified() {
            if wayland {
                return Err(unmodified_only(DeliveryMode::Foreground));
            }
            reach::admit_desktop_keys().await?;
        }
        let space = desktop_input_space(&input.call).await?;
        let at = call.desktop_pixel(input.desktop_point(self).await?, f64::round);
        let (x, y) = (f64::from(at.0), f64::from(at.1));
        let id = cursor::key(call);
        cursor::reveal(&self.state, &id, x, y, false);
        let sent = spawn_blocking_bounded("desktop click", foreground_budget(0), move |req| {
            let (n, button) = (press.count, press.button);
            let held = held(&press.modifiers);
            crate::desktop::desktop().click_desktop(req, &space, at, n, button, &held)
        });
        worked(sent.await)?;
        self.state.cursor_registry.click(&id, x, y);
        Ok(super::sent::on_desktop())
    }

    pub(super) async fn button_target(&self, input: Input<Self, Click>) -> Result<Button, Refusal> {
        if is_wayland() || is_inject_mode() {
            return Err(Refusal::background(
                "This compositor accepts only complete button gestures.",
            ));
        }
        // Even on hosts with an agent pointer, a cross-call hold uses posted
        // events. A one-shot accessibility click cannot substitute for a press.
        let pid = input.pid;
        spawn_blocking(move || {
            if synthetic_pointer_is_dropped(pid) {
                Err(BackgroundUnavailable::SyntheticPointerDropped.refusal())
            } else if crate::toolkit::is_chromium_embedder(pid) {
                Err(BackgroundUnavailable::ChromiumInput.refusal())
            } else if crate::toolkit::is_webkitgtk_embedder(pid) {
                Err(BackgroundUnavailable::WebKitSyntheticInput.refusal())
            } else {
                Ok(())
            }
        })
        .await
        .map_err(Refusal::task)??;
        let aim = self.click_aim(&input).await?;
        let target = WindowTarget::new(input.pid, aim.xid);
        let at = spawn_blocking(move || {
            let (x, y) = rounded(aim.local(input.pid, true)?);
            crate::input::button_target(target, x, y, input.action.button)
        });
        worked(at.await)
    }

    async fn click_aim(&self, input: &Input<Self, Click>) -> Result<Aim, Refusal> {
        let (press, call, pid) = (Press::of(&input.action), &input.call, input.pid);
        let xid = input.window_id.unwrap_or_default();
        if call.delivery.is_foreground() && press.modified() {
            reach::admit_keys(pid, xid).await?;
        }
        let seat = seat_input::route(call.delivery);
        if press.modified() {
            match seat {
                Some(route) => {
                    let detail = "the agent seat can't hold a modifier key during a click";
                    return Err(seat_input::refusal(route, detail));
                }
                None if is_wayland() => return Err(unmodified_only(call.delivery)),
                None => {}
            }
        }
        if let Some(token) = prove_token_element(pid, &input.element).await? {
            refuse_if_disabled(pid, input.window_id, Some(&token)).await?;
            let (way, screen) = element::way(pid, xid, &token, &press, call.delivery).await?;
            if matches!(
                &way,
                element::Way::Press {
                    redirected: Some(_)
                }
            ) {
                crate::security_prompt::refuse_redirect(call.prompt, pid)?;
            }
            return Ok(Aim {
                xid,
                press,
                seat,
                screen,
                reported_screen: screen,
                target: Target::Element {
                    token: Box::new(token),
                    way,
                },
                output: None,
            });
        }
        let (Some(xid), Some(point)) = (input.window_id, input.point) else {
            return Err(invalid(
                "a click needs element_token, or window_id with x and y",
            ));
        };
        if call.capture_id.is_some() && call.desktop_frame {
            let detail = "capture_id already names the frame of x and y, so it takes no \
                          coordinate_space";
            return Err(invalid(detail));
        }
        let mut accessible_only = false;
        if seat != Some(DeliveryRoute::Background) {
            let chromium = reach::admit_chromium(pid, call.delivery);
            accessible_only = chromium.is_err() && !is_wayland() && press.plain_left();
            if !accessible_only {
                chromium?;
            }
            // Before the frame is asked for: native Wayland may legitimately
            // withhold the screenshot it needs.
            reach::admit_wayland_focus(call.delivery, true)?;
        }
        let local = if call.desktop_frame {
            local_point(xid, point).await?
        } else if call.capture_id.is_some() {
            // A Chromium accessibility miss must leave the image for a foreground retry.
            input
                .admit_pixels(self, accessible_only, &[])
                .await?
                .point()
        } else {
            let scale = screenshot_scale(&self.state, call, pid, Some(xid))?;
            (point.0 * scale, point.1 * scale)
        };
        let (screen, reported_screen, output) = if !is_wayland() {
            let screen = screen_point(xid, local).await;
            (screen, screen, None)
        } else if seat.is_some() && !press.tries_atspi(call.delivery) {
            (None, None, None)
        } else {
            worked(spawn_blocking(move || wayland::aim(xid, local)).await)?
        };
        Ok(Aim {
            xid,
            press,
            seat,
            screen,
            reported_screen,
            target: Target::Pixel {
                local,
                accessible_only,
            },
            output,
        })
    }

    async fn click_show(&self, act: &Act) {
        act.aim.show(&self.state, &cursor::key(&act.input.call));
    }

    /// A compositor's seat and the nested compositor's socket address one
    /// window, whatever is in front.
    fn click_front(&self, act: &Act) -> Option<Front> {
        let aim = &act.aim;
        if aim.seat.is_some() || is_inject_mode() {
            return None;
        }
        let window = Window {
            pid: act.input.pid,
            id: aim.xid,
        };
        // On X11 the way back itself looks for the menu a right click opened.
        let mode = session_policy().click_of(aim.press.button);
        let options = ForegroundOptions::pointer();
        Some(Front::new(window, options, mode, foreground_budget(0)))
    }
}

impl Native {
    async fn control_press(&self, act: &mut Act) -> Result<Attempt, Refusal> {
        let (pid, delivery) = (act.input.pid, act.input.call.delivery);
        let (aim, xid) = (&act.aim, act.aim.xid);
        let token = match &aim.target {
            Target::Element { token, way } => {
                let foreground_seat = aim.seat == Some(DeliveryRoute::Foreground);
                if matches!(way, element::Way::Act) {
                    let sent = element::act(pid, xid, token, delivery, foreground_seat).await;
                    if let Some(sent) = sent {
                        let sent = note_action_still_running(sent, pid).await;
                        return sent.map(Attempt::Done);
                    }
                    Dispatch::current().check().map_err(input_refusal)?;
                }
                token
            }
            Target::Pixel { .. } if !aim.press.tries_atspi(delivery) => {
                return Ok(Attempt::Fallback)
            }
            Target::Pixel {
                local,
                accessible_only,
            } => {
                let sent = match (is_wayland(), aim.screen.map(rounded)) {
                    (true, screen) => by_accessibility(pid, xid, screen).await,
                    (false, _) => self.at_point(act, *local, *accessible_only).await,
                };
                return Ok(match sent {
                    Some(sent) => Attempt::Done(aim.located(sent)?),
                    None => Attempt::Fallback,
                });
            }
        };
        if aim.seat.is_none() {
            reach::admit_chromium(pid, delivery)?;
            reach::admit_wayland_focus(delivery, true)?;
        }
        if !is_wayland() {
            return Ok(Attempt::Fallback);
        }
        let seat = aim.seat.is_some();
        let (local, placed) = wayland::place(pid, xid, (**token).clone(), delivery, seat).await?;
        (act.aim.screen, act.aim.reported_screen, act.aim.output) = placed;
        act.aim.target = Target::Pixel {
            local,
            accessible_only: false,
        };
        Ok(Attempt::Fallback)
    }

    async fn bg_pointer(&self, act: Act) -> Result<DeliveryOutcome, Refusal> {
        let (pid, xid) = (act.input.pid, act.aim.xid);
        let (button, count) = (act.aim.press.button, act.aim.press.count);
        let (call, inject) = (act.input.call.clone(), is_inject_mode());
        let act = std::sync::Arc::new(act);
        let aim = act.clone();
        if act.aim.seat.is_none() && !inject && act.aim.press.is_dropped_by(pid) {
            return Err(BackgroundUnavailable::SyntheticPointerDropped.refusal());
        }
        if act.aim.seat.is_some() || inject {
            let place = move || aim.aim.local(pid, false);
            let (x, y) = match act.aim.target {
                Target::Pixel { local, .. } => local,
                Target::Element { .. } => worked(spawn_blocking(place).await)?,
            };
            let Some(route) = act.aim.seat else {
                let click =
                    move |req: Request<'_>| inject_click(req, pid, x, y, count as u32, button);
                let sent = spawn_blocking_bounded("click", foreground_budget(0), click).await;
                let transport = ActionTransport::LinuxCuaCompositorInject;
                let sent = worked(sent).map(|()| DeliveryOutcome::sent(transport, call.delivery));
                return act.aim.located(sent);
            };
            let button = u32::from(button);
            let click = Action::Click {
                x,
                y,
                button,
                count,
            };
            let (mut aim, state, owner) = (act.aim.clone(), self.state.clone(), cursor::key(&call));
            let worker = seat_input::spawn(&call, route, move |cancel| {
                if aim.screen.is_none() {
                    (aim.screen, aim.reported_screen, aim.output) =
                        wayland::aim(xid, (x, y)).map_err(input_refusal)?;
                    if let Err(error) = cancel.check() {
                        return aim.located(seat_input::reply(route, Err(error)));
                    }
                    aim.show(&state, &owner);
                }
                let raw = execute(Some(owner), (pid, xid), click.into(), route, None, cancel);
                aim.located(seat_input::reply(route, raw))
            });
            return match worker {
                Err(refusal) => act.aim.located(Err(refusal)),
                Ok((_guard, dispatch)) => dispatch.await.unwrap_or_else(|e| {
                    act.aim.located(seat_input::finished(route, Err(e), false))
                }),
            };
        }
        // Whatever the click opens may take the focus: guard and restore.
        let cursor_id = cursor::key(&call);
        let sent = spawn_blocking_bounded("click", foreground_budget(0), move |req| {
            let aim = &aim.aim;
            let (x, y) = aim.local(pid, true)?;
            let press = || aim.press.behind(req, &cursor_id, xid, (x as i32, y as i32));
            let (sent, guard) = guarded(req, Some(pid), press)?;
            Ok(naming_focused_cell(
                with_focus_guard(sent, guard.as_ref()),
                pid,
            ))
        });
        act.aim.located(worked(sent.await))
    }

    fn fg_pointer(&self, front: &ForegroundGuard, act: &Act) -> Result<DeliveryOutcome, Refusal> {
        let (pid, aim, press) = (act.input.pid, &act.aim, &act.aim.press);
        if let Target::Element {
            token,
            way: element::Way::ActInFront { hidden },
        } = &aim.target
        {
            return element::act_in_front(front, token, hidden);
        }
        front.later(move |sent| naming_focused_cell(sent, pid));
        let sent = front.run(|req| {
            if let Some(output) = aim.output {
                click_focused(req, output, press.count as u32, press.button)?;
                return Ok(in_front(ActionTransport::LinuxLibei));
            }
            // GTK, Qt, Chromium and Firefox drop synthetic button events, and
            // a headless X server has no agent pointer; XTest is real input to
            // all of them and gives the widget the keyboard focus.
            let (x, y) = rounded(match (&aim.target, aim.screen) {
                (Target::Pixel { local: (x, y), .. }, _) => {
                    window_local_to_screen(aim.xid, *x, *y)?
                }
                (_, Some(place)) => place,
                (_, None) => anyhow::bail!("the element has no place on the screen"),
            });
            crate::input::send_click_xtest_desktop_with_modifiers(
                req,
                x,
                y,
                press.button,
                press.count,
                &held(&press.modifiers),
            )?;
            Ok(in_front(ActionTransport::LinuxXTest).at(f64::from(x), f64::from(y)))
        });
        let sent = sent.map_err(|error| element_refusal(None, error));
        let sent = match &aim.target {
            Target::Element {
                way:
                    element::Way::Press {
                        redirected: Some(to),
                    },
                ..
            } => sent.map(|sent| {
                let went = format!("redirected the press to {to}");
                sent.evidence(EvidenceKind::NativeApiResult, went)
            }),
            _ => sent,
        };
        aim.located(sent)
    }
}

/// The accessibility action of the control at a screen point. `None` when
/// nothing was sent.
async fn by_accessibility(
    pid: u32,
    xid: u64,
    screen: Option<(i32, i32)>,
) -> Option<Result<DeliveryOutcome, Refusal>> {
    let (x, y) = screen?;
    let act = move || perform_action_at_screen_point(Request::default(), pid, xid, x, y);
    match spawn_blocking(act).await {
        Ok(Ok(Some(_))) => Some(Ok(behind(ActionTransport::LinuxAtSpiAction))),
        // Sent and failed: a pointer click would click twice.
        Ok(Err(error)) if input_may_have_landed(&error) => Some(Err(may_have_landed(&error))),
        _ => None,
    }
}

impl Native {
    /// The action of the control at a point of an X11 window. `None` when it
    /// has none and a pointer may still press there.
    async fn at_point(
        &self,
        act: &Act,
        local: (f64, f64),
        accessible_only: bool,
    ) -> Option<Result<DeliveryOutcome, Refusal>> {
        let (call, pid, xid) = (&act.input.call, act.input.pid, act.aim.xid);
        let (x, y) = (local.0 as i32, local.1 as i32);
        // Whatever the action opens may take the focus: guard and restore.
        let sent = spawn_blocking_bounded("click", foreground_budget(0), move |req| {
            guarded(req, Some(pid), || {
                match perform_action_at_point_in(req, pid, xid, x, y) {
                    Err(error) if !input_may_have_landed(&error) => Ok(None),
                    hit => hit,
                }
            })
        });
        let sent = match sent.await {
            Ok(Ok((Some(hit), guard))) => Ok(with_focus_guard(hit_outcome(&hit), guard.as_ref())),
            Ok(Ok((None, _))) if accessible_only => {
                return Some(Err(BackgroundUnavailable::ChromiumInput.refusal()))
            }
            Ok(Ok((None, _))) => return None,
            Ok(Err(error)) => Err(element_refusal(None, error)),
            Err(lost) => Err(Refusal::task(lost)),
        };
        if accessible_only && call.capture_id.is_some() {
            let _ = act.input.admit_pixels(self, false, &[]).await;
        }
        Some(sent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn offset_pixel_aim() -> Aim {
        Aim {
            xid: 7,
            press: Press {
                button: 1,
                count: 1,
                modifiers: Vec::new(),
            },
            seat: None,
            screen: Some((2030.0, -650.0)),
            reported_screen: Some((110.0, 80.0)),
            target: Target::Pixel {
                local: (10.0, 20.0),
                accessible_only: false,
            },
            output: None,
        }
    }

    #[test]
    fn aim_located_rounds_window_and_desktop_frame_points_consistently() {
        let mut aim = offset_pixel_aim();
        aim.target = Target::Pixel {
            local: (150.5, 100.5),
            accessible_only: false,
        };
        aim.reported_screen = Some((170.5, 140.5));
        let ok = aim
            .located(Ok(in_front(ActionTransport::LinuxLibei)))
            .unwrap();
        assert_eq!(ok.screen, Some((171.0, 141.0)));

        let err = aim
            .located(Err(Refusal::background("blocked")))
            .unwrap_err();
        let fault = err.fault().unwrap();
        let at = fault.at.expect("pixel point attached to refusal");
        assert_eq!(at.window, (151, 101));
        assert_eq!(at.screen, Some((171, 141)));
    }

    #[test]
    fn bg_pointer_attaches_the_desktop_frame_point_to_a_seat_refusal() {
        use cua_driver_core::element_token::ResolvedElement;
        use futures_util::FutureExt;

        let native = Native {
            state: State::new(),
        };
        for reported in [Some((110.0, 80.0)), None] {
            let mut aim = offset_pixel_aim();
            aim.seat = Some(DeliveryRoute::Background);
            aim.reported_screen = reported;
            let input = Input {
                call: Default::default(),
                action: Click {
                    hold: None,
                    button: "left".into(),
                    count: 1,
                    modifiers: Vec::new(),
                    action: "click".into(),
                    debug_image_out: None,
                    recorded: None,
                },
                desktop: false,
                pid: std::process::id(),
                window_id: Some(aim.xid),
                element: ResolvedElement::None,
                point: Some((10.0, 20.0)),
            };
            // An anonymous call reaches the seat's lifecycle check but sends no input.
            let refused = native
                .bg_pointer(Act { input, aim })
                .now_or_never()
                .expect("a resolved pixel must reach seat admission without a worker")
                .unwrap_err();
            let fault = refused.fault().unwrap();
            assert_eq!(fault.detail, "authenticated lifecycle required");
            let at = fault.at.expect("seat refusal must identify the pixel");
            assert_eq!(at.window, (10, 20));
            assert_eq!(at.screen, reported.map(rounded));
        }
    }
}

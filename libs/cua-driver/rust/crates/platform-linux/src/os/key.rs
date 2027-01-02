// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::{
    budget::foreground_budget,
    cursor,
    element::{
        focus_element, focus_nested_point, grab_focus, keyboard_window, prove_token_element,
    },
    reach,
    refuse::{element_refusal, worked},
    sent::{background_key, held, in_front, on_focused, terminal, Keystrokes},
    wm_chord::{close_window, closes_window, split_key_combo},
    Native,
};
use crate::{
    atspi::TokenElement,
    input::{action::spawn_blocking_bounded, ForegroundOptions, Request},
    interaction::{session_policy, ForegroundGuard, Front},
    tty::inject_terminal_input,
    wayland::{
        agent_seat::{
            Action,
            DeliveryRoute::{self, Background, Foreground},
        },
        is_inject_mode, is_wayland, keyboard_route, seat_input,
    },
};
use cua_driver_core::os::Sent;
use cua_driver_core::{
    action_record::ActionTransport,
    command::Call,
    desktop_state::{spawn_blocking, Window},
    os::{Aimed, Attempt, DeliveryOutcome, Input, Key, Refusal},
};

/// True when `key` names the Enter key in the shared X keysym vocabulary
/// (`key_name_to_keysym`). The terminal pty short-circuit below applies to
/// every spelling of that physical key — `enter`, `return`, any case — so an
/// agent following the documented key names cannot silently lose the keypress
/// on a terminal window (terminals discard synthetic XSendEvent keys).
fn is_enter_key(key: &str) -> bool {
    crate::input::key_name_to_keysym(key).ok() == Some(0xFF0D)
}

#[cfg(test)]
#[test]
fn every_documented_spelling_of_enter_reaches_the_terminal() {
    for key in ["enter", "Enter", "ENTER", "return", "Return", "RETURN"] {
        assert!(is_enter_key(key), "{key}");
    }
    for key in ["tab", "escape", "space", ""] {
        assert!(!is_enter_key(key), "{key}");
    }
}

/// Turn a modified `press_key` request into the chord an underlying keyboard
/// path expects when it takes a single key and no separate modifier list.
///
/// Returns `None` when there is nothing to promote, so the caller keeps the
/// plain single-key route. Dropping the modifiers instead is not a silent
/// no-op: the bare key still reaches the app and is typed as a character.
fn press_key_chord(mods: &[String], key: &str) -> Option<Vec<String>> {
    if mods.is_empty() {
        return None;
    }
    let mut chord = mods.to_vec();
    chord.push(key.to_owned());
    Some(chord)
}

/// The window and the widget that take the keys.
#[derive(Clone)]
pub(crate) struct Keyboard {
    pub(crate) window: Window,
    pub(crate) element: Option<TokenElement>,
    pub(crate) seat: Option<DeliveryRoute>,
}

impl Keyboard {
    pub(crate) fn index(&self) -> Option<usize> {
        self.element.as_ref().map(|element| element.index)
    }

    /// Give the focus to the widget at a point of the nested compositor's
    /// window. Everywhere else that takes a click.
    pub(crate) async fn focus_at(
        &self,
        os: &Native,
        call: &Call,
        point: Option<(f64, f64)>,
    ) -> Result<bool, Refusal> {
        let Window { pid, id: xid } = self.window;
        if let Some(point) = point.filter(|_| self.seat.is_none() && is_inject_mode()) {
            focus_nested_point(&os.state, call, pid, xid, point).await?;
            return Ok(true);
        }
        Ok(false)
    }

    /// A click for the focus may have started an action that is still running.
    pub(crate) async fn admit_after_click(&self, point: Option<(f64, f64)>) -> Result<(), Refusal> {
        match point {
            Some(_) => reach::admit_keys(self.window.pid, self.window.id).await,
            None => Ok(()),
        }
    }

    /// The window to take to the front, unless a seat or the nested compositor
    /// addresses it where it is.
    pub(crate) fn front(
        &self,
        mode: crate::interaction::RestoreMode,
        budget: std::time::Duration,
    ) -> Option<Front> {
        let direct = self.seat.is_some() || is_inject_mode();
        let options = ForegroundOptions::keyboard();
        (!direct).then(|| Front::new(self.window, options, mode, budget))
    }

    /// Show the cursor at the element or the point, else over the window.
    pub(crate) async fn reveal(
        &self,
        os: &Native,
        call: &Call,
        point: Option<(f64, f64)>,
        element_visual: bool,
    ) {
        // The primary seat's click shows itself.
        if self.seat == Some(Foreground) && point.is_some() {
            return;
        }
        let (Window { pid, id: xid }, element) = (self.window, self.element.clone());
        cursor::reveal_keyboard(&os.state, call, pid, xid, element, point, element_visual).await;
    }

    /// Send to the primary seat, with the element's widget focused.
    pub(crate) async fn by_primary_seat(
        self,
        call: &Call,
        input: impl Into<crate::wayland::agent_seat::Input> + Send + 'static,
    ) -> Result<DeliveryOutcome, Refusal> {
        let Window { pid, id: xid } = self.window;
        if let Some(element) = self.element {
            seat_input::focus(call, pid, xid, element).await?;
        }
        seat_input::send(call, pid, xid, Foreground, input).await
    }

    /// The nested cua-compositor addresses the owning Wayland client. The
    /// widget takes the focus first, and the focused toplevel stays.
    pub(crate) async fn by_injection(
        self,
        call: &Call,
        send: impl FnOnce() -> anyhow::Result<()> + Send + 'static,
    ) -> Result<DeliveryOutcome, Refusal> {
        if let Some(element) = self.element {
            focus_element(element).await?;
        }
        worked(spawn_blocking(send).await)?;
        let transport = ActionTransport::LinuxCuaCompositorInject;
        Ok(DeliveryOutcome::sent(transport, call.delivery))
    }
}

pub(crate) struct Aim {
    keyboard: Keyboard,
    key: String,
    modifiers: Vec<String>,
    /// The window manager closes the window for it.
    closes_window: bool,
}

type Act = Aimed<Native, Key, Aim>;

impl Native {
    pub(super) async fn send_key(&self, input: Input<Self, Key>) -> Sent {
        if input.desktop {
            return self.key_screen(input).await;
        }
        let mut act = Aimed::prepare(self, input, Self::key_aim, Self::key_show).await?;
        if act.input.point.is_some() && !self.key_focus_at(&mut act).await? {
            act.focus(self).await?;
        }
        if let Attempt::Done(sent) = self.control_key(&mut act).await? {
            return Ok(sent);
        }
        act.deliver(self, Self::key_front, Self::bg_key, Self::fg_key)
            .await
    }

    async fn key_screen(&self, input: Input<Self, Key>) -> Result<DeliveryOutcome, Refusal> {
        let Key { key, modifiers, .. } = input.action;
        reach::admit_desktop_keys().await?;
        cursor::reveal_keyboard(&self.state, &input.call, 0, 0, None, None, false).await;
        let budget = foreground_budget(1);
        let sent = spawn_blocking_bounded("desktop press_key", budget, move |req| {
            if is_wayland() {
                return press_focused(req, &key, &modifiers).map(drop);
            }
            Keystrokes::Chord(&key, &held(&modifiers)).by_xtest(req)
        });
        worked(sent.await)?;
        Ok(on_focused())
    }

    async fn key_aim(&self, input: &Input<Self, Key>) -> Result<Aim, Refusal> {
        let delivery = input.call.delivery;
        let (combo, key) = split_key_combo(&input.action.key);
        let mut modifiers = input.action.modifiers.clone();
        modifiers.extend(combo);
        let window = keyboard_window(input.pid, input.window_id).await?;
        let Window { pid, id: xid } = window;
        let element = prove_token_element(pid, &input.element).await?;
        let seat = seat_input::route(delivery);
        if let Some(route) = seat {
            if input.window_id.is_none() {
                return Err(seat_input::refusal(route, "keys need an exact window_id"));
            }
            if route == Background && (element.is_some() || input.point.is_some()) {
                let detail = "background keys go to the whole window; click the child first";
                return Err(seat_input::refusal(route, detail));
            }
            if key.len() > 1 && key.contains('+') {
                return Err(seat_input::refusal(route, "invalid modified key chord"));
            }
        }
        let mut closes = false;
        if seat != Some(Background) {
            reach::admit_chromium(pid, delivery)?;
            reach::admit_webkit_keys(pid, delivery)?;
            reach::admit_gtk_keys(pid, delivery)?;
            reach::admit_wayland_focus(delivery, true)?;
            closes = closes_window(&key, &modifiers, delivery)?;
            if !closes {
                reach::admit_qt_shortcut(pid, xid, &modifiers, delivery)?;
            }
        }
        if seat == Some(Foreground) {
            seat_input::foreground_available()?;
        }
        Ok(Aim {
            keyboard: Keyboard {
                window,
                element,
                seat,
            },
            key,
            modifiers,
            closes_window: closes,
        })
    }

    async fn key_show(&self, act: &Act) {
        let (point, keyboard) = (act.input.point, &act.aim.keyboard);
        if act.aim.closes_window {
            return;
        }
        keyboard.reveal(self, &act.input.call, point, false).await;
    }

    async fn key_focus_at(&self, act: &mut Act) -> Result<bool, Refusal> {
        if act.aim.closes_window {
            return Ok(true);
        }
        let (call, point) = (&act.input.call, act.input.point);
        act.aim.keyboard.focus_at(self, call, point).await
    }

    fn key_front(&self, act: &Act) -> Option<Front> {
        let budget = foreground_budget(1);
        act.aim.keyboard.front(session_policy().key, budget)
    }
}

/// Send the key to the surface that has the focus. `press_key_focused`
/// carries no modifier list, so a modified request has to become a chord,
/// otherwise the modifiers are dropped and the bare key is typed as a
/// character (Ctrl+S inserts a literal "s").
fn press_focused(
    req: Request<'_>,
    key: &str,
    modifiers: &[String],
) -> anyhow::Result<keyboard_route::KeyboardVia> {
    match press_key_chord(modifiers, key) {
        Some(keys) => crate::wayland::hotkey_focused(req, &keys),
        None => crate::wayland::press_key_focused(req, key),
    }
}

impl Native {
    async fn control_key(&self, act: &mut Act) -> Result<Attempt, Refusal> {
        let aim = &act.aim;
        if aim.closes_window {
            return Ok(Attempt::Fallback);
        }
        aim.keyboard.admit_after_click(act.input.point).await?;
        if aim.keyboard.seat.is_some() || is_inject_mode() || is_wayland() {
            return Ok(Attempt::Fallback);
        }
        let Window { pid, id: xid } = aim.keyboard.window;
        let delivery = act.input.call.delivery;
        if let Some(element) = aim.keyboard.element.clone() {
            // GTK presents the toplevel on GrabFocus, and that restack while
            // the foreground is held would revoke its own proof.
            if delivery.is_foreground() {
                focus_element(element).await?;
            }
        } else if aim.modifiers.is_empty() && is_enter_key(&aim.key) {
            let enter = move |_: Request<'_>| inject_terminal_input(pid, xid, "\n");
            let sent = spawn_blocking_bounded("press_key", foreground_budget(1), enter);
            if worked(sent.await)? {
                return Ok(Attempt::Done(terminal(delivery)));
            }
        }
        Ok(Attempt::Fallback)
    }

    async fn bg_key(&self, act: Act) -> Result<DeliveryOutcome, Refusal> {
        let (call, aim) = (&act.input.call, act.aim);
        let (window, seat) = (aim.keyboard.window, aim.keyboard.seat);
        let Window { pid, id: xid } = window;
        let (key, modifiers) = (aim.key, aim.modifiers);
        if let Some(route) = seat {
            let modifiers = modifiers.iter().map(|key| key.to_lowercase()).collect();
            let press = Action::Key { key, modifiers };
            return match route {
                Foreground => aim.keyboard.by_primary_seat(call, press).await,
                Background => seat_input::send(call, pid, xid, route, press).await,
            };
        }
        if aim.closes_window {
            return close_window(pid, xid).await;
        }
        if is_inject_mode() {
            let chord = press_key_chord(&modifiers, &key);
            let send = move || match chord {
                None => crate::wayland::inject_press_key(Request::default(), pid, &key),
                Some(chord) => crate::wayland::inject_hotkey(Request::default(), pid, &chord),
            };
            return aim.keyboard.by_injection(call, send).await;
        }
        let cursor_id = cursor::mpx_key(&self.state, call);
        let point = act.input.point;
        let point = point.map(|(x, y)| (x.round() as i32, y.round() as i32));
        let sent = spawn_blocking_bounded("press_key", foreground_budget(1), move |req| {
            let element = aim.keyboard.element.as_ref();
            background_key(req, &cursor_id, window, point, &key, &modifiers, element)
        });
        worked(sent.await)
    }

    /// Synthetic XSendEvent keys are dropped by GTK/Qt/Chromium/Firefox, so
    /// X11 uses XTest. The toolkit keeps the widget focus an earlier click or
    /// GrabFocus set.
    fn fg_key(&self, front: &ForegroundGuard, act: &Act) -> Result<DeliveryOutcome, Refusal> {
        let aim = &act.aim;
        let sent = front.run(|req| {
            if !is_wayland() {
                Keystrokes::Chord(&aim.key, &held(&aim.modifiers)).by_xtest(req)?;
                return Ok(in_front(ActionTransport::LinuxXTest));
            }
            if let Some(element) = &aim.keyboard.element {
                grab_focus(req, element)?;
            }
            let via = press_focused(req, &aim.key, &aim.modifiers)?;
            let sent = in_front(ActionTransport::LinuxLibei);
            Ok(keyboard_route::noted(sent, Some(via)))
        });
        sent.map_err(|error| element_refusal(aim.keyboard.index(), error))
    }
}

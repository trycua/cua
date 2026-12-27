// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::{
    backend::Native,
    budget::foreground_budget,
    cursor,
    element::{
        focus_by_pixel, focus_nested_inject_target, grab_focus, keyboard_window,
        prove_token_element,
    },
    reach,
    refuse::{element_refusal, worked},
    sent::{background_key_route, KeyRoute},
    wm_chord::{chord_name, close_window, closes_window, split_key_combo},
};
use crate::{
    atspi::TokenElement,
    input::{action::spawn_blocking_bounded, delivery::DeliveryMode, ForegroundOptions, Request},
    interaction::{session_policy, with_target_foreground, with_x11_foreground},
    tty::inject_terminal_input,
    wayland::{
        agent_seat::{
            Action,
            DeliveryRoute::{self, Background, Foreground},
        },
        is_inject_mode, is_wayland, keyboard_route, seat_input,
    },
};
use async_trait::async_trait;
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery},
    call::Call,
    desktop_state::{spawn_blocking, Window},
    os_backend::{DeliveryOutcome, Input, Key, Perform, Refusal},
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
    pub(crate) pid: u32,
    pub(crate) xid: u64,
    pub(crate) element: Option<TokenElement>,
    pub(crate) seat: Option<DeliveryRoute>,
}

impl Keyboard {
    /// Give the focus to the widget at a point of the window.
    pub(crate) async fn focus_at(
        &self,
        os: &Native,
        call: &Call,
        point: (f64, f64),
    ) -> Result<(), Refusal> {
        let (pid, xid) = (self.pid, self.xid);
        if self.seat == Some(Foreground) {
            seat_input::focus(os, call, pid, xid, None, Some(point)).await
        } else if is_inject_mode() {
            focus_nested_inject_target(&os.state, call, pid, xid, None, Some(point)).await
        } else {
            focus_by_pixel(os, pid, xid, point, call).await
        }
    }

    /// Show the cursor at the element or the point, else over the window.
    pub(crate) async fn reveal(
        &self,
        os: &Native,
        call: &Call,
        point: Option<(f64, f64)>,
        element_visual: bool,
    ) {
        let (pid, xid, element) = (self.pid, self.xid, self.element.clone());
        cursor::reveal_keyboard(&os.state, call, pid, xid, element, point, element_visual).await;
    }

    pub(crate) fn index(&self) -> Option<usize> {
        self.element.as_ref().map(|element| element.index)
    }
}

pub(crate) struct Aim {
    keyboard: Keyboard,
    key: String,
    modifiers: Vec<String>,
    /// What the primary seat presses, with the chord taken apart.
    seat_chord: Option<Action>,
    /// The window manager closes the window for it.
    closes_window: bool,
}

impl Aim {
    fn modifiers(&self) -> Vec<&str> {
        self.modifiers.iter().map(String::as_str).collect()
    }
}

#[async_trait]
impl Perform<Key> for Native {
    type Aim = Aim;

    async fn on_screen(&self, input: Input<Self, Key>) -> Result<DeliveryOutcome, Refusal> {
        let Key { key, modifiers, .. } = input.action;
        reach::admit_desktop_keys().await?;
        cursor::reveal_keyboard(&self.state, &input.call, 0, 0, None, None, false).await;
        let wayland = is_wayland();
        let budget = foreground_budget(1);
        let sent = spawn_blocking_bounded("desktop press_key", budget, move |req| {
            if wayland {
                return press_focused(req, &key, press_key_chord(&modifiers, &key)).map(drop);
            }
            let modifiers: Vec<&str> = modifiers.iter().map(String::as_str).collect();
            crate::input::send_key_xtest(req, &key, &modifiers)
        });
        worked(sent.await)?;
        Ok(DeliveryOutcome::untargeted(if wayland {
            ActionTransport::LinuxLibei
        } else {
            ActionTransport::LinuxXTest
        }))
    }

    async fn aim(&self, input: &Input<Self, Key>) -> Result<Aim, Refusal> {
        let delivery = input.call.delivery;
        let (combo, key) = split_key_combo(&input.action.key);
        let mut modifiers = input.action.modifiers.clone();
        modifiers.extend(combo);
        let (pid, xid) = keyboard_window(input.pid, input.window_id).await?;
        let element = prove_token_element(pid, &input.element, "press_key").await?;
        let seat = seat_input::route(delivery);
        let refused = |detail| Err(seat_input::refusal(seat.unwrap_or(Background), detail));
        let (mut closes, mut seat_chord) = (false, None);
        if seat == Some(Background) {
            if input.window_id.is_none() {
                return refused("an exact window_id is required for isolated keys");
            }
            if element.is_some() || input.point.is_some() {
                return refused(
                    "isolated keys address the exact top-level; first click the child explicitly",
                );
            }
        } else {
            reach::admit_chromium(pid, delivery)?;
            reach::admit_webkit_keys(pid, delivery)?;
            reach::admit_gtk_keys(pid, delivery)?;
            reach::admit_wayland_focus(delivery, true)?;
            closes = closes_window(pid, &key, &modifiers, delivery)?;
            if !closes {
                reach::admit_qt_shortcut(pid, xid, &modifiers, delivery)?;
            }
        }
        if seat == Some(Foreground) {
            if input.window_id.is_none() {
                return refused("an exact window_id is required");
            }
            seat_chord = Some(seat_input::chord(key.clone(), modifiers.clone())?);
        }
        Ok(Aim {
            keyboard: Keyboard {
                pid,
                xid,
                element,
                seat,
            },
            key,
            modifiers,
            seat_chord,
            closes_window: closes,
        })
    }

    async fn show(&self, input: &Input<Self, Key>, aim: &Aim) {
        // The primary seat's click shows itself.
        if aim.closes_window || (aim.seat_chord.is_some() && input.point.is_some()) {
            return;
        }
        let point = input.point;
        aim.keyboard.reveal(self, &input.call, point, false).await;
    }

    async fn focus_at(&self, input: &Input<Self, Key>, aim: &mut Aim) -> Result<bool, Refusal> {
        if let Some(point) = input.point.filter(|_| !aim.closes_window) {
            aim.keyboard.focus_at(self, &input.call, point).await?;
        }
        Ok(true)
    }

    async fn behind(&self, input: Input<Self, Key>, aim: Aim) -> Result<DeliveryOutcome, Refusal> {
        let (call, delivery) = (&input.call, input.call.delivery);
        let Window { pid, id: xid } = aim.window();
        if aim.keyboard.seat == Some(Background) {
            let Aim { key, modifiers, .. } = aim;
            let press = Action::Key { key, modifiers };
            return seat_input::send_action(call, pid, xid, Background, press).await;
        }
        if aim.closes_window {
            return close_window(pid, xid, chord_name(&aim.key, &aim.modifiers)).await;
        }
        if is_inject_mode() {
            return self.inject_key(call, aim).await;
        }
        let cursor_id = cursor::key(call);
        let point = input.point;
        let point = point.map(|(x, y)| (x.round() as i32, y.round() as i32));
        let sent = spawn_blocking_bounded("press_key", foreground_budget(1), move |req| {
            if aim.enters_terminal()? {
                return Ok(KeyRoute::Terminal);
            }
            let (key, modifiers) = (&aim.key, aim.modifiers());
            let element = aim.keyboard.element.as_ref();
            let window = aim.window();
            background_key_route(req, &cursor_id, window, point, key, &modifiers, element)
        });
        Ok(worked(sent.await)?.outcome(delivery))
    }

    async fn in_front(
        &self,
        input: Input<Self, Key>,
        mut aim: Aim,
    ) -> Result<DeliveryOutcome, Refusal> {
        let call = &input.call;
        let Window { pid, id: xid } = aim.window();
        if let Some(press) = aim.seat_chord.take() {
            let element = aim.keyboard.element;
            seat_input::focus(self, call, pid, xid, element, None).await?;
            return seat_input::send_action(call, pid, xid, Foreground, press).await;
        }
        if is_inject_mode() {
            return self.inject_key(call, aim).await;
        }
        if is_wayland() {
            return wayland_key(aim).await;
        }
        x11_foreground_key(aim).await
    }
}

/// Send the key to the surface that has the focus. `press_key_focused`
/// carries no modifier list, so a modified request has to become a chord,
/// otherwise the modifiers are dropped and the bare key is typed as a
/// character (Ctrl+S inserts a literal "s").
fn press_focused(
    req: Request<'_>,
    key: &str,
    chord: Option<Vec<String>>,
) -> anyhow::Result<keyboard_route::KeyboardVia> {
    match chord {
        Some(keys) => crate::wayland::hotkey_focused(req, &keys),
        None => crate::wayland::press_key_focused(req, key),
    }
}

impl Aim {
    fn window(&self) -> Window {
        Window {
            pid: self.keyboard.pid,
            id: self.keyboard.xid,
        }
    }

    /// Whether the key was Enter for a terminal, and is in its pty.
    fn enters_terminal(&self) -> anyhow::Result<bool> {
        let Keyboard {
            pid, xid, element, ..
        } = &self.keyboard;
        Ok(element.is_none()
            && self.modifiers.is_empty()
            && is_enter_key(&self.key)
            && inject_terminal_input(*pid, *xid, "\n")?)
    }
}

impl Native {
    /// The nested cua-compositor addresses the owning Wayland client directly.
    async fn inject_key(&self, call: &Call, aim: Aim) -> Result<DeliveryOutcome, Refusal> {
        let chord = press_key_chord(&aim.modifiers, &aim.key);
        let (
            Keyboard {
                pid, xid, element, ..
            },
            key,
        ) = (aim.keyboard, aim.key);
        focus_nested_inject_target(&self.state, call, pid, xid, element, None).await?;
        let sent = spawn_blocking(move || match chord {
            None => crate::wayland::inject_press_key(Request::default(), pid, &key),
            Some(chord) => crate::wayland::inject_hotkey(Request::default(), pid, &chord),
        });
        worked(sent.await)?;
        let mode = if call.delivery.is_foreground() {
            ActualDelivery::Foreground
        } else {
            ActualDelivery::Unknown
        };
        Ok(DeliveryOutcome::sent(
            ActionTransport::LinuxXSendEvent,
            mode,
        ))
    }
}

async fn wayland_key(aim: Aim) -> Result<DeliveryOutcome, Refusal> {
    let index = aim.keyboard.index();
    let sent = spawn_blocking_bounded("press_key", foreground_budget(1), move |req| {
        let Window { pid, id: xid } = aim.window();
        with_target_foreground(req, pid, xid, session_policy().key, |req| {
            if let Some(element) = &aim.keyboard.element {
                grab_focus(req, element)?;
            }
            press_focused(req, &aim.key, press_key_chord(&aim.modifiers, &aim.key))
        })
    });
    let via = sent.await.map_err(Refusal::task)?;
    let via = via.map_err(|error| element_refusal("press_key", index, error))?;
    let mode = ActualDelivery::Foreground;
    let sent = DeliveryOutcome::sent(ActionTransport::LinuxXSendEvent, mode);
    Ok(keyboard_route::noted(sent, Some(via)))
}

/// Foreground delivery is one atomic activate-and-XTest transaction. A
/// preceding PX click establishes internal widget focus and gives the prior
/// top-level back; this transaction activates the target again, and the
/// toolkit keeps the widget focus it set. Synthetic XSendEvent keys are
/// dropped by GTK/Qt/Chromium/Firefox, so the foreground rung uses XTest.
async fn x11_foreground_key(aim: Aim) -> Result<DeliveryOutcome, Refusal> {
    // GrabFocus the addressed element before the activation transaction. GTK
    // presents the toplevel on GrabFocus, and that restack inside the
    // transaction would revoke its own proof.
    if let Some(element) = aim.keyboard.element.clone() {
        let index = Some(element.index);
        let focused = spawn_blocking_bounded("press_key", foreground_budget(1), move |req| {
            grab_focus(req, &element)
        });
        let focused = focused.await.map_err(Refusal::task)?;
        focused.map_err(|error| element_refusal("press_key", index, error))?;
    }
    let sent = spawn_blocking_bounded("press_key", foreground_budget(1), move |req| {
        if aim.enters_terminal()? {
            return Ok(KeyRoute::Terminal);
        }
        let (opts, mode) = (ForegroundOptions::keyboard(), session_policy().key);
        with_x11_foreground(req, aim.keyboard.xid, opts, mode, |req| {
            crate::input::send_key_xtest(req, &aim.key, &aim.modifiers())
        })
        .map(|((), report)| KeyRoute::Foreground(report))
    });
    Ok(worked(sent.await)?.outcome(DeliveryMode::Foreground))
}

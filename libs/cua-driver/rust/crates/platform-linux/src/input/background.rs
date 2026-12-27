// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background input addressed to one window with XSendEvent. It never moves
//! the focus; toolkits that drop synthetic events are routed elsewhere.

use super::*;

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct EventTarget {
    pub(super) window: Window,
    pub(super) local_x: i16,
    pub(super) local_y: i16,
    pub(super) root_x: i16,
    pub(super) root_y: i16,
}

impl EventTarget {
    pub(super) fn button(
        self,
        root: Window,
        button: u8,
        state: KeyButMask,
        pressed: bool,
    ) -> ButtonPressEvent {
        ButtonPressEvent {
            response_type: if pressed {
                BUTTON_PRESS_EVENT
            } else {
                BUTTON_RELEASE_EVENT
            },
            detail: button,
            root,
            event: self.window,
            root_x: self.root_x,
            root_y: self.root_y,
            event_x: self.local_x,
            event_y: self.local_y,
            state: if pressed {
                state
            } else {
                state | button_state_mask(button)
            },
            same_screen: true,
            ..Default::default()
        }
    }

    pub(super) fn key(
        self,
        root: Window,
        response_type: u8,
        detail: u8,
        state: KeyButMask,
    ) -> KeyPressEvent {
        KeyPressEvent {
            response_type,
            detail,
            root,
            event: self.window,
            root_x: self.root_x,
            root_y: self.root_y,
            event_x: self.local_x,
            event_y: self.local_y,
            state,
            same_screen: true,
            ..Default::default()
        }
    }
}

pub(super) fn point_in_rect(x: i32, y: i32, geom: &GetGeometryReply) -> bool {
    x >= geom.x as i32
        && y >= geom.y as i32
        && x < geom.x as i32 + geom.width as i32
        && y < geom.y as i32 + geom.height as i32
}

pub(super) fn window_path_at_point(
    conn: &RustConnection,
    window: Window,
    local_x: i32,
    local_y: i32,
) -> Result<Vec<(Window, i32, i32, EventMask)>> {
    let attributes = conn.get_window_attributes(window)?.reply()?;
    let mut path = vec![(window, local_x, local_y, attributes.all_event_masks)];
    let tree = conn.query_tree(window)?.reply()?;
    for child in tree.children.iter().rev() {
        let Ok(geom) = conn.get_geometry(*child)?.reply() else {
            continue;
        };
        if !point_in_rect(local_x, local_y, &geom) {
            continue;
        }
        let child_x = local_x - geom.x as i32;
        let child_y = local_y - geom.y as i32;
        path.extend(window_path_at_point(conn, *child, child_x, child_y)?);
        break;
    }
    Ok(path)
}

pub(super) fn deepest_event_target(
    path: &[(Window, i32, i32, EventMask)],
    required_masks: EventMask,
) -> (Window, i32, i32) {
    path.iter()
        .rev()
        .find(|(_, _, _, selected)| selected.contains(required_masks))
        .or_else(|| path.last())
        .map(|&(window, x, y, _)| (window, x, y))
        .expect("window path always contains its toplevel")
}

pub(super) fn click_event_target(path: &[(Window, i32, i32, EventMask)]) -> (Window, i32, i32) {
    deepest_event_target(path, EventMask::BUTTON_PRESS)
}

pub(super) fn build_event_target(
    conn: &RustConnection,
    xid: u64,
    x: i32,
    y: i32,
    window: Window,
    local_x: i32,
    local_y: i32,
) -> Result<EventTarget> {
    let top = xid as Window;
    let root = conn.setup().roots[0].root;
    let root_pos = conn.translate_coordinates(top, root, 0, 0)?.reply()?;
    Ok(EventTarget {
        window,
        local_x: local_x as i16,
        local_y: local_y as i16,
        root_x: (root_pos.dst_x as i32 + x) as i16,
        root_y: (root_pos.dst_y as i32 + y) as i16,
    })
}

pub(super) fn resolve_event_target(
    conn: &RustConnection,
    xid: u64,
    x: i32,
    y: i32,
) -> Result<EventTarget> {
    let path = window_path_at_point(conn, xid as Window, x, y)?;
    let &(window, local_x, local_y, _) = path.last().context("no window at the point")?;
    build_event_target(conn, xid, x, y, window, local_x, local_y)
}

pub(super) fn resolve_click_event_target(
    conn: &RustConnection,
    xid: u64,
    x: i32,
    y: i32,
) -> Result<EventTarget> {
    let top = xid as Window;
    let path = window_path_at_point(conn, top, x, y)?;
    // Button bindings commonly select only ButtonPress (Tk's <Button-1> is one
    // example). Route the complete synthetic click to that same client-owned
    // window: splitting release onto a different geometric leaf does not form a
    // coherent toolkit click sequence.
    let target = click_event_target(&path);
    build_event_target(conn, xid, x, y, target.0, target.1, target.2)
}

pub(super) fn button_state_mask(button: u8) -> KeyButMask {
    match button {
        1 => KeyButMask::BUTTON1,
        2 => KeyButMask::BUTTON2,
        3 => KeyButMask::BUTTON3,
        4 => KeyButMask::BUTTON4,
        5 => KeyButMask::BUTTON5,
        _ => KeyButMask::from(0u16),
    }
}

/// Tell a window it gained or lost the focus without changing the X11 input
/// focus or the active window. This runs toolkit-level focus handlers (e.g.
/// Qt5's AT-SPI bridge); pair each `focused` with a later unfocused.
pub(crate) fn send_focus_event(req: Request<'_>, xid: u64, focused: bool) -> Result<()> {
    let (conn, _) = connect_x11_for_input(req)?;
    let window = Window::try_from(xid)?;
    // FocusIn and FocusOut share one layout.
    let event = FocusInEvent {
        response_type: if focused {
            FOCUS_IN_EVENT
        } else {
            FOCUS_OUT_EVENT
        },
        detail: NotifyDetail::NONLINEAR,
        sequence: 0,
        event: window,
        mode: NotifyMode::NORMAL,
    };
    req.send(|| conn.send_event(false, window, EventMask::FOCUS_CHANGE, event))?;
    conn.flush()?;
    Ok(())
}

/// Send a button click (down + up) to a window at window-local coordinates.
pub fn send_click(
    req: Request<'_>,
    xid: u64,
    x: i32,
    y: i32,
    count: usize,
    button: u8,
) -> Result<()> {
    send_click_with_modifiers(req, xid, x, y, count, button, &[])
}

/// Send a target-addressed X11 click whose event-state mask carries the named
/// modifiers. Unlike a plain AT-SPI action, this preserves multi-selection
/// semantics without changing the X input focus.
pub fn send_click_with_modifiers(
    req: Request<'_>,
    xid: u64,
    x: i32,
    y: i32,
    count: usize,
    button: u8,
    modifiers: &[&str],
) -> Result<()> {
    let (conn, _) = connect_x11_for_input(req)?;
    let root = conn.setup().roots[0].root;
    let modifier_state = modifiers_to_state(modifiers);

    for _ in 0..count {
        let target = resolve_click_event_target(&conn, xid, x, y)?;
        let press = target.button(root, button, modifier_state, true);
        let release = target.button(root, button, modifier_state, false);

        // The event mask selects recipients independently of the payload type.
        // Select the press client for both payloads so a press-only toolkit
        // binding (such as Tk's <Button-1>) receives one coherent click.
        req.send(|| conn.send_event(false, target.window, EventMask::BUTTON_PRESS, press))?
            .check()?;
        req.pause(Duration::from_millis(CLICK_DELAY_MS));
        conn.send_event(false, target.window, EventMask::BUTTON_PRESS, release)?
            .check()?;

        if count > 1 {
            req.pause(Duration::from_millis(80));
        }
    }
    settle_synthetic_events(&conn);
    Ok(())
}

pub fn send_button_down(req: Request<'_>, xid: u64, x: i32, y: i32, button: u8) -> Result<()> {
    let (conn, _) = connect_x11_for_input(req)?;
    let root = conn.setup().roots[0].root;
    let target = resolve_event_target(&conn, xid, x, y)?;
    let press = target.button(root, button, KeyButMask::default(), true);
    req.send(|| conn.send_event(false, target.window, EventMask::BUTTON_PRESS, press))?
        .check()?;
    settle_synthetic_events(&conn);
    Ok(())
}

pub(crate) fn send_motion(
    req: Request<'_>,
    xid: u64,
    x: i32,
    y: i32,
    button: Option<u8>,
) -> Result<()> {
    let (conn, _) = connect_x11_for_input(req)?;
    let root = conn.setup().roots[0].root;
    let target = resolve_event_target(&conn, xid, x, y)?;
    let motion = MotionNotifyEvent {
        response_type: MOTION_NOTIFY_EVENT,
        detail: Motion::NORMAL,
        sequence: 0,
        time: x11rb::CURRENT_TIME,
        root,
        event: target.window,
        child: x11rb::NONE,
        root_x: target.root_x,
        root_y: target.root_y,
        event_x: target.local_x,
        event_y: target.local_y,
        state: button
            .map(button_state_mask)
            .unwrap_or_else(|| KeyButMask::from(0u16)),
        same_screen: true,
    };
    req.send(|| conn.send_event(false, target.window, EventMask::POINTER_MOTION, motion))?;
    conn.flush()?;
    settle_synthetic_events(&conn);
    Ok(())
}

pub fn send_button_up(req: Request<'_>, xid: u64, x: i32, y: i32, button: u8) -> Result<()> {
    let (conn, _) = connect_x11_for_input(req)?;
    let root = conn.setup().roots[0].root;
    let target = resolve_event_target(&conn, xid, x, y)?;
    let release = target.button(root, button, KeyButMask::default(), false);
    conn.send_event(false, target.window, EventMask::BUTTON_RELEASE, release)?
        .check()?;
    settle_synthetic_events(&conn);
    Ok(())
}

/// Send a named key press to a window.
pub fn send_key(req: Request<'_>, xid: u64, key: &str, modifiers: &[&str]) -> Result<()> {
    send_key_to_target(req, xid, None, key, modifiers)
}

/// Send a named key to the deepest child at window-local coordinates without
/// activating the window. Coordinate keyboard actions use this so embedded
/// Chromium renderers receive the event on their input surface rather than on
/// the native top-level wrapper.
pub fn send_key_at(
    req: Request<'_>,
    xid: u64,
    x: i32,
    y: i32,
    key: &str,
    modifiers: &[&str],
) -> Result<()> {
    send_key_to_target(req, xid, Some((x, y)), key, modifiers)
}

pub(super) fn send_key_to_target(
    req: Request<'_>,
    xid: u64,
    point: Option<(i32, i32)>,
    key: &str,
    modifiers: &[&str],
) -> Result<()> {
    let (conn, _) = connect_x11_for_input(req)?;
    let target = point
        .map(|(x, y)| resolve_event_target(&conn, xid, x, y))
        .transpose()?;
    let target = target.unwrap_or(EventTarget {
        window: xid as Window,
        ..Default::default()
    });
    let window = target.window;
    let root = conn.setup().roots[0].root;

    // Resolve the named key to a keysym, then to a keycode. On sparse/headless
    // keymaps (e.g. a minimal Xwayland :0) the keysym may have no keycode at all
    // — historically this failed with "Keysym 0x.. not in keyboard map".
    // `keycode_for_keysym` instead borrows a spare keycode and hands back a guard
    // that restores the original mapping once the event has been delivered.
    let keysym = key_name_to_keysym(key)?;
    let mut mapping = conn.get_keyboard_mapping(8, 248)?.reply()?;
    let (keycode, remap_guard) = keycode_for_keysym(req, &conn, &mut mapping, keysym, key)?;

    // XSendEvent's state mask describes modifiers for one key event, but does
    // not update Chromium's internal modifier state by itself. Emit the
    // modifier transitions as part of the background chord so web handlers see
    // the same ordered sequence as physical input without activating the
    // target window.
    let mut remap_guards = Vec::new();
    let modifier_keycodes = modifier_codes(req, &conn, &mut mapping, modifiers, &mut remap_guards)?;
    let send_key_event = |response_type, detail, state, event_mask| {
        let event = target.key(root, response_type, detail, state);
        let send = || conn.send_event(false, window, event_mask, event);
        if response_type == KEY_RELEASE_EVENT {
            send().map_err(anyhow::Error::from)
        } else {
            req.send(send)
        }
    };

    let mut state_bits = 0u16;
    let mut pressed = 0;
    let result = (|| -> Result<()> {
        for (&modifier_keycode, modifier) in modifier_keycodes.iter().zip(modifiers) {
            send_key_event(
                KEY_PRESS_EVENT,
                modifier_keycode,
                KeyButMask::from(state_bits),
                EventMask::KEY_PRESS,
            )?;
            state_bits |= u16::from(modifiers_to_state(&[*modifier]));
            pressed += 1;
        }
        let state = KeyButMask::from(state_bits);
        send_key_event(KEY_PRESS_EVENT, keycode, state, EventMask::KEY_PRESS)?;
        conn.flush()?;
        req.pause(Duration::from_millis(KEY_DELAY_MS));
        send_key_event(KEY_RELEASE_EVENT, keycode, state, EventMask::KEY_RELEASE)?;
        Ok(())
    })();
    for (&modifier_keycode, modifier) in modifier_keycodes[..pressed].iter().zip(modifiers).rev() {
        send_key_event(
            KEY_RELEASE_EVENT,
            modifier_keycode,
            KeyButMask::from(state_bits),
            EventMask::KEY_RELEASE,
        )?;
        state_bits &= !u16::from(modifiers_to_state(&[*modifier]));
    }
    // Deliver releases before closing the connection, even without a key remap.
    conn.get_input_focus()?.reply()?;
    result?;

    // If we borrowed a spare keycode for this keysym, give the target client a
    // moment to translate the synthetic event under the temporary mapping before
    // we restore it. The keycode->keysym lookup is client-side, so restoring too
    // eagerly would race delivery. A server round-trip (which only returns once
    // our queued requests have been processed) plus a short settle keeps that
    // race closed; the guard then reinstates the original keysyms on drop.
    if remap_guard.is_some() || !remap_guards.is_empty() {
        sleep(Duration::from_millis(KEY_DELAY_MS));
    }
    drop(remap_guard);
    settle_synthetic_events(&conn);
    Ok(())
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Foreground input through XTest, which reaches whatever holds the focus.
//! Whatever a call presses or changes it also releases or restores, even
//! when it is abandoned.

use super::*;

pub(crate) const DOUBLE_CLICK_DELAY_MS: u64 = 50;

/// Persistent activation for `bring_to_front`. Like restoration, this uses
/// a private connection and never swaps Xlib's process-wide error handler.
pub(crate) fn x11_activate_window_persistent(xid: u64) -> Result<Option<u64>> {
    let x = focus_guard::X::open()?;
    let target = Window::try_from(xid)?;
    let prior = x.active_window();
    x.activate(target, prior.unwrap_or_default());
    x.set_focus(target, InputFocus::PARENT);
    Ok(prior.map(u64::from))
}

/// A verified foreground window gets a routed press, a distinct release,
/// and a client queue barrier in Activated::report. Bare desktop XTest has
/// no such target or barrier. Preserve its delivered hold interval.
pub(super) fn hold_unverified_tap(req: Request<'_>, ms: u64) {
    use cua_driver_core::desktop_state::{Dispatch, Mode};
    if !matches!(Dispatch::current().focus_guard(),
        Some((Mode::Active | Mode::Borrowed, w)) if w.id != 0 && w.pid != 0)
    {
        req.pause(Duration::from_millis(ms));
    }
}

/// How long dropping an abandoned call's [`Delivered`] waits for its
/// releases. It bounds the wait only: the releasing thread is not stopped,
/// and keeps the call's desktop lease until its X11 requests return.
pub(super) const ABANDONED_RELEASE_WAIT: Duration = Duration::from_secs(2);

/// XTest presses this call queued, and whether each is still held. A route
/// releases what is held on its own connection, even after a failure.
/// Abandoning the call shuts that connection, so the releases it still owes
/// cannot go out there: dropping this then sends them on a fresh connection
/// from a thread that holds the call's [`action::Action`], and with it the
/// desktop, until those releases are done. The drop waits for them at most
/// [`ABANDONED_RELEASE_WAIT`]; past it the thread still holds the desktop.
/// The server ignores a release for a key or button that is already up.
pub(super) struct Delivered<'a> {
    pub(super) req: Request<'a>,
    pub(super) conn: &'a RustConnection,
    pub(super) presses: Vec<(u8, u8, bool)>,
}

impl<'a> Delivered<'a> {
    pub(super) fn new(req: Request<'a>, conn: &'a RustConnection) -> Self {
        Self {
            req,
            conn,
            presses: Vec::new(),
        }
    }

    pub(super) fn press<C>(
        &mut self,
        kind: u8,
        detail: u8,
        send: impl FnOnce() -> Result<C, x11rb::errors::ConnectionError>,
    ) -> Result<C> {
        let sent = self.req.send(send)?;
        self.presses.push((kind + 1, detail, true));
        Ok(sent)
    }

    pub(super) fn press_keys(&mut self, keys: impl IntoIterator<Item = u8>) -> Result<()> {
        use x11rb::protocol::xtest::ConnectionExt as _;
        let conn = self.conn;
        for code in keys {
            self.press(KEY_PRESS_EVENT, code, || {
                conn.xtest_fake_input(KEY_PRESS_EVENT, code, 0, x11rb::NONE, 0, 0, 0)
            })?;
        }
        Ok(())
    }

    /// The release of the latest held `detail` went out.
    pub(super) fn released(&mut self, release: u8, detail: u8) {
        if let Some(press) = self
            .presses
            .iter_mut()
            .rev()
            .find(|press| **press == (release, detail, true))
        {
            press.2 = false;
        }
    }

    /// Release on `conn` whatever is still held, latest first.
    pub(super) fn release_held(&mut self) -> Result<()> {
        use x11rb::protocol::xtest::ConnectionExt as _;
        let mut result = Ok(());
        for (release, detail, held) in self.presses.iter_mut().rev().filter(|press| press.2) {
            *held = false;
            if let Err(error) =
                self.conn
                    .xtest_fake_input(*release, *detail, 0, x11rb::NONE, 0, 0, 0)
            {
                result = result.and(Err(error.into()));
            }
        }
        result
    }

    /// The server took every release: nothing is owed after abandon.
    pub(super) fn confirmed(&mut self) {
        self.presses.clear();
    }
}

impl Drop for Delivered<'_> {
    fn drop(&mut self) {
        if self.presses.is_empty() {
            return;
        }
        let Some(action) = self.req.abandoned() else {
            // A deadline or focus steal can veto the next press in a chord
            // without closing the connection. Release the admitted prefix.
            let _ = self.release_held();
            settle_synthetic_events(self.conn);
            return;
        };
        let presses: Vec<_> = self.presses.drain(..).collect();
        let release = move |conn: &RustConnection| -> Result<()> {
            use x11rb::protocol::xtest::ConnectionExt as _;
            for &(kind, detail, _) in presses.iter().rev() {
                conn.xtest_fake_input(kind, detail, 0, x11rb::NONE, 0, 0, 0)?;
            }
            Ok(())
        };
        if let Err(error) = send_abandoned(action, release) {
            tracing::warn!("releasing the input of an abandoned call failed: {error:#}");
        }
    }
}

/// Run `send` on a fresh connection for an abandoned call whose own
/// connection is shut, holding `action` (and its desktop) until the server
/// has taken what it sent.
pub(super) fn send_abandoned(
    action: Arc<action::Action>,
    send: impl FnOnce(&RustConnection) -> Result<()> + Send + 'static,
) -> Result<()> {
    let (done, finished) = std::sync::mpsc::channel();
    let pending = cua_driver_core::desktop_state::Dispatch::current().pending_release();
    std::thread::spawn(move || {
        let _pending = pending;
        let _desktop = action;
        let released = (|| -> Result<()> {
            let (conn, _) = RustConnection::connect(None)?;
            send(&conn)?;
            conn.get_input_focus()?.reply()?;
            Ok(())
        })();
        let _ = done.send(released);
    });
    finished.recv_timeout(ABANDONED_RELEASE_WAIT).map_err(|_| {
        anyhow!("the X server did not take the events within {ABANDONED_RELEASE_WAIT:?}")
    })?
}

/// Latched and locked modifiers that typing turns off for the text and puts
/// back afterwards. XTest key events go through the core keyboard's live XKB
/// state, so a modifier latched by StickyKeys or locked would turn each
/// character into a shortcut: with Ctrl latched, `c` arrives as Ctrl+C.
/// Caps Lock is left to [`CapsLockOff`]; Num Lock only changes the keypad,
/// which typing does not use, so it stays on. A modifier key that is held
/// down cannot be cleared this way, so the text is refused before any key.
pub(super) struct ModifiersOff<'a> {
    pub(super) req: Request<'a>,
    pub(super) conn: &'a RustConnection,
    pub(super) latched: u8,
    pub(super) locked: u8,
}

impl<'a> ModifiersOff<'a> {
    pub(super) fn engage(
        req: Request<'a>,
        conn: &'a RustConnection,
        modmap: &GetModifierMappingReply,
        mapping: &GetKeyboardMappingReply,
    ) -> Result<Option<Self>> {
        use x11rb::protocol::xkb::{self, ConnectionExt as _};
        if !use_xkb(conn)? {
            // Without XKB there are no latches, and only Lock locks.
            return Ok(None);
        }
        let state = conn.xkb_get_state(xkb::ID::USE_CORE_KBD.into())?.reply()?;
        if u16::from(state.base_mods) != 0 {
            bail!(
                "foreground_unavailable: a modifier key is held, so keys would not type what \
                 they say; {}",
                crate::wayland::NOTHING_TYPED
            );
        }
        let kept = u16::from(ModMask::LOCK) as u8 | num_lock_mask(modmap, mapping);
        let latched = u16::from(state.latched_mods) as u8;
        let locked = u16::from(state.locked_mods) as u8 & !kept;
        if latched | locked == 0 {
            return Ok(None);
        }
        let cleared = req.send(|| latch_lock_modifiers(conn, locked, 0, latched, 0))?;
        // Armed before the reply: a call abandoned while it waits has had
        // its modifiers cleared all the same, and dropping this restores them.
        let guard = Self {
            req,
            conn,
            latched,
            locked,
        };
        // A server that refuses the change stops the text before any key.
        cleared.check()?;
        Ok(Some(guard))
    }
}

/// Latch `latched` and lock `locked` on the core keyboard again.
pub(super) fn restore_modifiers(conn: &RustConnection, latched: u8, locked: u8) -> Result<()> {
    if !use_xkb(conn)? {
        bail!("the X server no longer offers XKB");
    }
    latch_lock_modifiers(conn, locked, locked, latched, latched)?.check()?;
    Ok(())
}

impl Drop for ModifiersOff<'_> {
    fn drop(&mut self) {
        let (latched, locked) = (self.latched, self.locked);
        if restore_modifiers(self.conn, latched, locked).is_ok() {
            return;
        }
        let Some(action) = self.req.abandoned() else {
            return;
        };
        let restore = move |conn: &RustConnection| restore_modifiers(conn, latched, locked);
        if let Err(error) = send_abandoned(action, restore) {
            tracing::warn!(
                "restoring latched and locked modifiers after an abandoned call failed: {error:#}"
            );
        }
    }
}

/// Ask for XKB on `conn`; the server refuses other XKB requests until then.
pub(super) fn use_xkb(conn: &RustConnection) -> Result<bool> {
    use x11rb::protocol::xkb::ConnectionExt as _;
    match conn.xkb_use_extension(1, 0) {
        Ok(cookie) => Ok(cookie.reply()?.supported),
        Err(x11rb::errors::ConnectionError::UnsupportedExtension) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// The modifier bits whose keys carry `Num_Lock`.
pub(super) fn num_lock_mask(
    modmap: &GetModifierMappingReply,
    mapping: &GetKeyboardMappingReply,
) -> u8 {
    const NUM_LOCK: u32 = 0xff7f;
    let kpm = modmap.keycodes_per_modifier() as usize;
    let per = mapping.keysyms_per_keycode as usize;
    let mut mask = 0;
    for (index, row) in modmap.keycodes.chunks(kpm.max(1)).take(8).enumerate() {
        let num_lock = row.iter().any(|&keycode| {
            // An empty slot in a modifier row is keycode 0.
            let Some(slot) = (keycode as usize).checked_sub(8) else {
                return false;
            };
            mapping
                .keysyms
                .get(slot * per..(slot + 1) * per)
                .is_some_and(|syms| syms.contains(&NUM_LOCK))
        });
        if num_lock {
            mask |= 1 << index;
        }
    }
    mask
}

/// XkbLatchModifiers and XkbLockModifiers on the core keyboard in one
/// request. xcb-proto, and with it x11rb, has the latch values byte as
/// padding, so the request is sent with that byte filled in, as Xlib does.
pub(super) fn latch_lock_modifiers(
    conn: &RustConnection,
    affect_locks: u8,
    locks: u8,
    affect_latches: u8,
    latches: u8,
) -> Result<x11rb::cookie::VoidCookie<'_, RustConnection>> {
    use x11rb::connection::RequestConnection as _;
    use x11rb::protocol::xkb;
    let opcode = conn
        .extension_information(xkb::X11_EXTENSION_NAME)?
        .ok_or(x11rb::errors::ConnectionError::UnsupportedExtension)?
        .major_opcode;
    let request = xkb::LatchLockStateRequest {
        device_spec: xkb::ID::USE_CORE_KBD.into(),
        affect_mod_locks: affect_locks.into(),
        mod_locks: locks.into(),
        lock_group: false,
        group_lock: xkb::Group::M1,
        affect_mod_latches: affect_latches.into(),
        latch_group: false,
        group_latch: 0,
    };
    let (buffers, fds) = request.serialize(opcode);
    let mut bytes = buffers[0].to_vec();
    // modLatches: deviceSpec at 4..6, then affectModLocks, modLocks,
    // lockGroup, groupLock, affectModLatches, and modLatches at 11.
    bytes[11] = latches;
    Ok(conn.send_request_without_reply(&[std::io::IoSlice::new(&bytes)], fds)?)
}

pub(super) struct CapsLockOff<'a> {
    pub(super) req: Request<'a>,
    pub(super) conn: &'a RustConnection,
    pub(super) keycode: u8,
}

impl<'a> CapsLockOff<'a> {
    pub(super) fn engage(
        req: Request<'a>,
        conn: &'a RustConnection,
        lock_keycodes: &[u8],
    ) -> Result<Option<Self>> {
        let root = conn.setup().roots[0].root;
        if !conn
            .query_pointer(root)?
            .reply()?
            .mask
            .contains(KeyButMask::LOCK)
        {
            return Ok(None);
        }
        let Some(keycode) = lock_keycodes.iter().copied().find(|&k| k != 0) else {
            return Ok(None);
        };
        req.send(|| Self::tap(conn, keycode))?;
        Ok(Some(Self { req, conn, keycode }))
    }

    pub(super) fn tap(
        conn: &RustConnection,
        keycode: u8,
    ) -> Result<(), x11rb::errors::ConnectionError> {
        use x11rb::protocol::xtest::ConnectionExt as _;
        for kind in [KEY_PRESS_EVENT, KEY_RELEASE_EVENT] {
            conn.xtest_fake_input(kind, keycode, 0, x11rb::NONE, 0, 0, 0)?;
        }
        conn.flush()
    }
}

/// Turn Caps Lock back on with `keycode`, unless the user already did.
pub(super) fn restore_caps_lock(conn: &RustConnection, keycode: u8) -> Result<()> {
    let root = conn.setup().roots[0].root;
    let mask = conn.query_pointer(root)?.reply()?.mask;
    if !mask.contains(KeyButMask::LOCK) {
        CapsLockOff::tap(conn, keycode)?;
    }
    Ok(())
}

impl Drop for CapsLockOff<'_> {
    fn drop(&mut self) {
        if restore_caps_lock(self.conn, self.keycode).is_ok() {
            return;
        }
        let Some(action) = self.req.abandoned() else {
            return;
        };
        let keycode = self.keycode;
        let restore = move |conn: &RustConnection| restore_caps_lock(conn, keycode);
        if let Err(error) = send_abandoned(action, restore) {
            tracing::warn!("turning Caps Lock back on after an abandoned call failed: {error:#}");
        }
    }
}

/// Press a named key (with optional modifiers) into whatever window holds X
/// keyboard focus, via the XTest extension. This is the REAL-input analogue of
/// [`send_key`]: XTest events are indistinguishable from physical input, so
/// GTK/Qt/Chromium/Firefox accept them — whereas the synthetic `XSendEvent`
/// path in [`send_key`] is silently dropped by those toolkits (they check the
/// `send_event` flag). Used by the `foreground` delivery rung, which activates
/// the target first, so XTest-to-focus lands on the intended widget.
///
/// Modifiers (e.g. `["ctrl"]`, `["ctrl","shift"]`) are pressed before and
/// released after the key. Modifier names resolve to their keysyms
/// (Control_L/Shift_L/Alt_L/Super_L), then to keycodes that are in the server's
/// modifier map, so the modifier mask actually engages. Sparse/headless keymaps
/// that lack a keysym borrow a spare keycode via
/// [`keycode_for_keysym`]; the returned guards restore the map on drop.
pub fn send_key_xtest(req: Request<'_>, key: &str, modifiers: &[&str]) -> Result<()> {
    let (conn, _) = connect_x11_for_input(req)?;
    let mut mapping = conn.get_keyboard_mapping(8, 248)?.reply()?;
    let mut guards = Vec::new();
    let mod_keycodes = modifier_codes(req, &conn, &mut mapping, modifiers, &mut guards)?;
    let keysym = key_name_to_keysym(key)?;
    let (keycode, needs_shift) = match char_to_keycode_shift(&mapping, keysym) {
        Some(found) => found,
        None => {
            let (kc, guard) = keycode_for_keysym(req, &conn, &mut mapping, keysym, key)?;
            if let Some(g) = guard {
                guards.push(g);
            }
            (kc, false)
        }
    };

    // Hold Shift around the key when it lives at the shifted level and the caller
    // didn't already pass Shift as a modifier. Resolve the Shift keycode from the
    // server's modifier map so the mask actually engages.
    let shift_requested = modifiers.iter().any(|m| m.eq_ignore_ascii_case("shift"));
    let auto_shift_kc = if needs_shift && !shift_requested {
        let modmap = conn.get_modifier_mapping()?.reply()?;
        let kpm = modmap.keycodes_per_modifier() as usize;
        modmap
            .keycodes
            .get(..kpm)
            .and_then(|s| s.iter().copied().find(|&k| k != 0))
    } else {
        None
    };

    // Press modifiers (+ auto-Shift), tap the key, release in reverse order.
    let mut delivered = Delivered::new(req, &conn);
    delivered.press_keys(
        mod_keycodes
            .into_iter()
            .chain(auto_shift_kc)
            .chain([keycode]),
    )?;
    // The server has routed the press before we queue its release.
    conn.get_input_focus()?.reply()?;
    hold_unverified_tap(req, KEY_DELAY_MS);
    delivered.release_held()?;
    conn.flush()?;
    delivered.confirmed();

    // Round-trip so the server actually PROCESSES (delivers) the injected XTEST
    // key events before this function returns and drops its short-lived
    // connection. `flush()` only writes the requests to the socket; without a
    // following reply-bearing request the connection can close before the server
    // routes the KeyPress/KeyRelease to the focused window, and the events are
    // dropped. Observed under Xtigervnc: identical raw `xtest_fake_input` calls
    // deliver when the connection stays alive but vanish from this short-lived
    // one — pointer events (send_click_xtest_desktop) survive, keyboard events do
    // not. Unconditional (previously only ran for spare-keycode remaps).
    let _ = conn.get_input_focus()?.reply();
    if !guards.is_empty() {
        // Spare-keycode remap: give the target a beat to translate the events
        // under the temporary mapping before the guards restore it on drop.
        sleep(Duration::from_millis(KEY_DELAY_MS));
    }
    drop(guards);
    Ok(())
}

/// Screen-absolute click via the XTest extension — the desktop-target
/// foreground click. It warps the real pointer to `(x, y)` and injects a true
/// button press/release there, so the event lands on whatever window owns that
/// screen pixel (the Linux peer of the Windows `WindowFromPoint` + macOS
/// global-HID `CGEvent` desktop click).
///
/// XTest delivering to the focused / under-pointer window is precisely why the
/// *background* paths above use `XSendEvent` instead (see the module header) —
/// but it is exactly what desktop scope wants: the agent has located the target
/// by vision on the whole screen and issues a real screen-absolute pointer
/// click. `button` is an X button number (1=left, 2=middle, 3=right).
pub(crate) fn send_click_xtest_desktop(
    req: Request<'_>,
    x: i32,
    y: i32,
    button: u8,
    count: usize,
) -> Result<()> {
    send_click_xtest_desktop_with_modifiers(req, x, y, button, count, &[])
}

/// Move into place with any requested modifiers held. Always release held
/// buttons and keys, even when a motion or a later press fails.
pub(super) fn xtest_gesture(
    req: Request<'_>,
    modifiers: &[&str],
    (x, y): (i32, i32),
    gesture: impl FnOnce(&mut Delivered<'_>, Window) -> Result<()>,
) -> Result<()> {
    use x11rb::protocol::xtest::ConnectionExt as _;
    let (conn, screen) = connect_x11_for_input(req)?;
    let root = conn.setup().roots[screen].root;
    let mut guards = Vec::new();
    let mut delivered = Delivered::new(req, &conn);
    let result = (|| {
        if !modifiers.is_empty() {
            let mut mapping = conn.get_keyboard_mapping(8, 248)?.reply()?;
            delivered.press_keys(modifier_codes(
                req,
                &conn,
                &mut mapping,
                modifiers,
                &mut guards,
            )?)?;
        }
        req.send(|| conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, x as i16, y as i16, 0))?;
        gesture(&mut delivered, root)
    })();
    let released = delivered.release_held();
    let complete = (|| -> Result<()> {
        conn.get_input_focus()?.reply()?;
        Ok(())
    })();
    if complete.is_ok() {
        delivered.confirmed();
    }
    result.and(released).and(complete)
}

/// Real XTest click with physical modifier down/up transitions around the
/// pointer gesture. Used only after the caller selected foreground delivery.
pub fn send_click_xtest_desktop_with_modifiers(
    req: Request<'_>,
    x: i32,
    y: i32,
    button: u8,
    count: usize,
    modifiers: &[&str],
) -> Result<()> {
    use x11rb::protocol::xtest::ConnectionExt as _;
    xtest_gesture(req, modifiers, (x, y), |delivered, root| {
        let conn = delivered.conn;
        let count = count.max(1);
        for click_index in 0..count {
            let press = delivered.press(BUTTON_PRESS_EVENT, button, || {
                conn.xtest_fake_input(BUTTON_PRESS_EVENT, button, 0, root, x as i16, y as i16, 0)
            })?;
            // Confirm the press before queueing the corresponding release.
            press.check()?;
            hold_unverified_tap(req, CLICK_DELAY_MS);
            conn.xtest_fake_input(BUTTON_RELEASE_EVENT, button, 0, root, x as i16, y as i16, 0)?
                .check()?;
            delivered.released(BUTTON_RELEASE_EVENT, button);
            if click_index + 1 < count {
                // Keep the existing gap between completed click pairs.
                req.pause(Duration::from_millis(DOUBLE_CLICK_DELAY_MS));
            }
        }
        Ok(())
    })
}

/// Move the real X11 pointer to a screen-absolute desktop coordinate.
pub(crate) fn send_move_xtest_desktop(req: Request<'_>, x: i32, y: i32) -> Result<()> {
    xtest_gesture(req, &[], (x, y), |_, _| Ok(()))
}

/// Scroll the window under a screen-absolute point via real XTest wheel-button
/// events. X11 buttons 4/5 are vertical up/down and 6/7 horizontal left/right.
pub(crate) fn send_scroll_xtest_desktop(
    req: Request<'_>,
    x: i32,
    y: i32,
    direction: &str,
    amount: usize,
) -> Result<()> {
    use x11rb::protocol::xtest::ConnectionExt as _;
    let button = match direction {
        "up" => 4,
        "down" => 5,
        "left" => 6,
        "right" => 7,
        other => anyhow::bail!("unknown desktop scroll direction: {other}"),
    };
    xtest_gesture(req, &[], (x, y), |delivered, root| {
        let conn = delivered.conn;
        for _ in 0..amount.max(1) {
            delivered.press(BUTTON_PRESS_EVENT, button, || {
                conn.xtest_fake_input(BUTTON_PRESS_EVENT, button, 0, root, x as i16, y as i16, 0)
            })?;
            conn.xtest_fake_input(BUTTON_RELEASE_EVENT, button, 0, root, x as i16, y as i16, 0)?;
            delivered.released(BUTTON_RELEASE_EVENT, button);
        }
        Ok(())
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn send_drag_xtest_desktop_with_modifiers(
    req: Request<'_>,
    from_x: i32,
    from_y: i32,
    to_x: i32,
    to_y: i32,
    button: u8,
    duration_ms: u64,
    steps: usize,
    modifiers: &[&str],
) -> Result<()> {
    use x11rb::protocol::xtest::ConnectionExt as _;
    let steps = steps.max(1);
    let delay = duration_ms / steps as u64;
    xtest_gesture(req, modifiers, (from_x, from_y), |delivered, root| {
        let conn = delivered.conn;
        delivered.press(BUTTON_PRESS_EVENT, button, || {
            conn.xtest_fake_input(
                BUTTON_PRESS_EVENT,
                button,
                0,
                root,
                from_x as i16,
                from_y as i16,
                0,
            )
        })?;
        conn.flush()?;
        for step in 1..=steps {
            let t = step as f64 / steps as f64;
            let x = f64::from(from_x) + (f64::from(to_x) - f64::from(from_x)) * t;
            let y = f64::from(from_y) + (f64::from(to_y) - f64::from(from_y)) * t;
            req.send(|| {
                conn.xtest_fake_input(
                    MOTION_NOTIFY_EVENT,
                    0,
                    0,
                    root,
                    x.round() as i16,
                    y.round() as i16,
                    0,
                )
            })?;
            conn.flush()?;
            if delay > 0 {
                req.pause(Duration::from_millis(delay));
            }
        }
        conn.xtest_fake_input(
            BUTTON_RELEASE_EVENT,
            button,
            0,
            root,
            to_x as i16,
            to_y as i16,
            0,
        )?;
        delivered.released(BUTTON_RELEASE_EVENT, button);
        Ok(())
    })
}

#[cfg(test)]
mod admission_tests {
    use super::*;

    #[test]
    fn an_x11_send_past_its_action_is_refused_before_it_is_queued() {
        let action = action::Action::new(Duration::from_secs(60));
        let req = Request::new(&action);
        assert_eq!(req.send(|| Ok::<_, anyhow::Error>(1)).unwrap(), 1);
        action.abandon();
        req.send(|| -> Result<()> { panic!("queued after abandon") })
            .unwrap_err();

        let expired = action::Action::new(Duration::ZERO);
        let req = Request::new(&expired);
        req.send(|| -> Result<()> { panic!("queued past the deadline") })
            .unwrap_err();
    }

    use crate::test_env::{self, Xvfb};

    /// Map a window whose client reads its events only after `busy`, then
    /// answers every ping. Returns the window and the time of its first read.
    fn busy_client(
        display: &str,
        answers_ping: bool,
        busy: Duration,
    ) -> (Window, std::thread::JoinHandle<Instant>) {
        use x11rb::wrapper::ConnectionExt as _;
        let (client, screen) = RustConnection::connect(Some(display)).unwrap();
        let root = client.setup().roots[screen].root;
        let window = test_env::window(&client, root, &CreateWindowAux::new());
        if answers_ping {
            let atom = |name: &[u8]| client.intern_atom(false, name).unwrap().reply();
            let protocols = atom(b"WM_PROTOCOLS").unwrap().atom;
            let ping = atom(b"_NET_WM_PING").unwrap().atom;
            client
                .change_property32(
                    PropMode::REPLACE,
                    window,
                    protocols,
                    AtomEnum::ATOM,
                    &[ping],
                )
                .unwrap();
        }
        client.map_window(window).unwrap();
        client.get_input_focus().unwrap().reply().unwrap();
        let answering = std::thread::spawn(move || {
            sleep(busy);
            let read_at = Instant::now();
            let until = read_at + Duration::from_millis(400);
            while let Some(event) = event_before(&client, until) {
                if let x11rb::protocol::Event::ClientMessage(mut pong) = event {
                    pong.response_type = CLIENT_MESSAGE_EVENT;
                    pong.window = root;
                    client
                        .send_event(false, root, EventMask::SUBSTRUCTURE_NOTIFY, pong)
                        .unwrap();
                    client.flush().unwrap();
                }
            }
            read_at
        });
        (window, answering)
    }

    #[test]
    fn a_pointer_step_is_reported_once_and_only_after_the_watch_began() {
        use x11rb::protocol::{xinput::ConnectionExt as _, xtest::ConnectionExt as _};
        let server = Xvfb::start();
        let display = server.display.clone();
        let (user, _) = RustConnection::connect(Some(&display)).unwrap();
        user.xinput_xi_query_version(2, 2).unwrap().reply().unwrap();
        // The id every X server gives its first master pointer.
        let pointer = 2;
        let step = || {
            let relative = 1;
            user.xtest_fake_input(MOTION_NOTIFY_EVENT, relative, 0, x11rb::NONE, 1, 0, 0)
                .unwrap()
                .check()
                .unwrap();
        };
        let reported = |motion: &PointerMotion| {
            let conn = motion.0.as_ref().expect("motion can be watched");
            let mut reports = 0;
            conn.get_input_focus().unwrap().reply().unwrap();
            while let Some(event) = conn.poll_for_event().unwrap() {
                reports += i32::from(matches!(event, x11rb::protocol::Event::XinputRawMotion(_)));
            }
            reports
        };
        step();
        let motion = PointerMotion::watch(Some(&display), pointer);
        assert_eq!(reported(&motion), 0);
        step();
        motion.pause(Duration::from_secs(3600));
        // The pause took the one report there was.
        assert_eq!(reported(&motion), 0);
        step();
        assert_eq!(reported(&motion), 1);

        // Nothing to report: the pause is bounded, watched or not.
        for motion in [motion, PointerMotion::watch(Some(":none"), pointer)] {
            let started = Instant::now();
            motion.pause(PointerMotion::UNFED);
            assert!(started.elapsed() >= PointerMotion::UNFED);
        }
    }

    #[test]
    fn input_counts_as_handled_only_after_a_busy_client_answered() {
        let server = Xvfb::start();
        let display = server.display.clone();
        let (conn, _) = RustConnection::connect(Some(&display)).unwrap();
        let (window, answering) = busy_client(&display, true, Duration::from_millis(80));
        let until = Instant::now() + Duration::from_secs(5);
        assert!(client_handled_input(&conn, window, until));
        let handled_at = Instant::now();
        assert!(handled_at < until);
        assert!(
            handled_at >= answering.join().unwrap() + crate::x11_focus_ready::POST_FOCUS_SETTLE
        );
    }

    #[test]
    fn input_is_never_called_handled_without_an_answer_in_time() {
        let server = Xvfb::start();
        let display = server.display.clone();
        let (conn, _) = RustConnection::connect(Some(&display)).unwrap();
        let (silent, _) = busy_client(&display, false, Duration::ZERO);
        let until = Instant::now() + Duration::from_secs(5);
        assert!(!client_handled_input(&conn, silent, until));
        let (stuck, _) = busy_client(&display, true, Duration::from_secs(1));
        let until = Instant::now() + Duration::from_millis(60);
        assert!(!client_handled_input(&conn, stuck, until));
        assert!(Instant::now() >= until);
    }

    #[test]
    fn a_popup_wait_ends_at_the_next_paint_not_at_pixels_already_there() {
        let server = Xvfb::start();
        let display = server.display.clone();
        let (conn, _) = RustConnection::connect(Some(&display)).unwrap();
        let (client, screen) = RustConnection::connect(Some(&display)).unwrap();
        let screen = &client.setup().roots[screen];
        let popup = client.generate_id().unwrap();
        let look = CreateWindowAux::new()
            .override_redirect(1)
            .background_pixel(screen.white_pixel);
        client
            .create_window(
                0,
                popup,
                screen.root,
                0,
                0,
                50,
                50,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &look,
            )
            .unwrap();
        client.map_window(popup).unwrap();
        client.get_input_focus().unwrap().reply().unwrap();

        let until = Instant::now() + Duration::from_millis(100);
        hover::await_paint(&conn, popup, until);
        assert!(
            Instant::now() >= until,
            "nothing painted after the wait began"
        );

        let painting = std::thread::spawn(move || {
            sleep(Duration::from_millis(100));
            let painted_at = Instant::now();
            client.clear_area(false, popup, 0, 0, 0, 0).unwrap();
            client.flush().unwrap();
            sleep(Duration::from_millis(200));
            painted_at
        });
        let until = Instant::now() + Duration::from_secs(5);
        hover::await_paint(&conn, popup, until);
        let ended_at = Instant::now();
        assert!(ended_at < until);
        assert!(ended_at >= painting.join().unwrap());
    }

    #[test]
    fn a_veto_between_presses_releases_the_admitted_modifier() -> Result<()> {
        use cua_driver_core::desktop_state::{Dispatch, Mode, Window as Target, Worker};
        use x11rb::protocol::xtest::ConnectionExt as _;
        let server = Xvfb::start();
        let display = server.display.clone();
        let (conn, screen) = RustConnection::connect(Some(&display))?;
        let root = conn.setup().roots[screen].root;
        conn.set_input_focus(InputFocus::PARENT, root, x11rb::CURRENT_TIME)?;
        let target = Target {
            pid: std::process::id(),
            id: root.into(),
        };
        let worker = Worker::begin(target, target, Mode::Active, |_| Ok(()))?;
        worker.validate(|| {
            anyhow::ensure!(conn.get_input_focus()?.reply()?.focus == root);
            Ok(())
        })?;
        let key = conn.get_modifier_mapping()?.reply()?.keycodes[0];
        let held = || -> Result<bool> {
            Ok(conn.query_keymap()?.reply()?.keys[usize::from(key / 8)] & (1 << (key % 8)) != 0)
        };
        assert!(!held()?);
        worker.run(|| {
            let mut keys = Delivered::new(Request::default(), &conn);
            keys.press(KEY_PRESS_EVENT, key, || {
                conn.xtest_fake_input(KEY_PRESS_EVENT, key, 0, x11rb::NONE, 0, 0, 0)
            })?;
            assert!(held()?);
            Dispatch::current().interrupt("test cancellation");
            keys.press::<()>(KEY_PRESS_EVENT, key, || panic!("queued after cancellation"))
                .unwrap_err();
            Ok(())
        })?;
        assert!(!held()?, "Shift was still down after the interrupted chord");
        Ok(())
    }

    #[test]
    fn a_drag_abandoned_after_its_press_still_releases_the_button() {
        let server = Xvfb::start();
        let display = server.display.clone();
        let _display = crate::test_env::x11_display(&display);
        let action = action::Action::new(Duration::from_secs(60));
        let dragging = {
            let action = action.clone();
            std::thread::spawn(move || {
                let req = Request::new(&action);
                send_drag_xtest_desktop_with_modifiers(req, 10, 10, 200, 200, 1, 3000, 30, &[])
            })
        };
        let (observer, screen) = RustConnection::connect(Some(&display)).unwrap();
        let root = observer.setup().roots[screen].root;
        let held = || {
            let mask = observer.query_pointer(root).unwrap().reply().unwrap().mask;
            mask.contains(KeyButMask::BUTTON1)
        };
        let pressed_by = std::time::Instant::now() + Duration::from_secs(2);
        while !held() {
            assert!(
                std::time::Instant::now() < pressed_by,
                "the drag never pressed"
            );
            sleep(Duration::from_millis(20));
        }
        action.abandon();
        dragging.join().unwrap().unwrap_err();
        assert!(!held(), "the abandoned drag left button 1 held");
    }
}

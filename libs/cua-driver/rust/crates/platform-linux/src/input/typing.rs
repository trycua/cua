// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Text as key events, with spare keycodes for characters the layout lacks.

use super::*;

/// Type a string by sending KeyPress/KeyRelease events for each character.
pub fn send_type_text(req: Request<'_>, xid: u64, text: &str) -> Result<()> {
    send_type_text_with_delay(req, xid, text, 0)
}

/// Pause for `d` unless it is zero.
pub(super) fn pause_unless_zero(req: Request<'_>, d: Duration) {
    if !d.is_zero() {
        req.pause(d);
    }
}

#[cfg(test)]
pub(super) fn type_text_with_preflight<G>(
    text: &str,
    keymap: &GetKeyboardMappingReply,
    mut remap: impl FnMut(char, &mut GetKeyboardMappingReply) -> Result<(u8, Option<G>)>,
    mut send: impl FnMut(u8, bool) -> Result<()>,
) -> Result<Vec<G>> {
    let mut mapping = keymap.clone();
    let mut guards = Vec::new();
    let mut resolved = std::collections::HashMap::new();
    let mut keys = Vec::new();
    for ch in text.chars() {
        let key = match resolved.get(&ch).copied() {
            Some(key) => key,
            None => {
                let key = match char_to_keycode_shift(&mapping, mpx_keyboard::keysym_for_char(ch)) {
                    Some(key) => key,
                    None => {
                        let (keycode, guard) = remap(ch, &mut mapping).map_err(|error| {
                            let needed = x11_text_plan::missing_keysym_count(
                                text,
                                keymap.keysyms_per_keycode,
                                &keymap.keysyms,
                            );
                            anyhow::anyhow!(
                                "typed 0 of {} characters: the text needs {needed} spare keycodes: {error:#}",
                                text.chars().count()
                            )
                        })?;
                        guards.extend(guard);
                        (keycode, false)
                    }
                };
                resolved.insert(ch, key);
                key
            }
        };
        keys.push(key);
    }
    for (keycode, needs_shift) in keys {
        send(keycode, needs_shift)?;
    }
    Ok(guards)
}

/// Type a string with an additional `inter_char_ms` delay between each character.
pub fn send_type_text_with_delay(
    req: Request<'_>,
    xid: u64,
    text: &str,
    inter_char_ms: u64,
) -> Result<()> {
    let (conn, _) = connect_x11_for_input(req)?;
    type_text_on(req, &conn, Some(xid as Window), text, inter_char_ms)
}

/// Type `text` into whatever window currently holds X keyboard focus, using the
/// XTest extension. Unlike [`send_type_text`] (synthetic XSendEvent, which GTK/Qt
/// silently drop for key input), XTest injects *real* input events, so they
/// actually reach the focused widget — a spreadsheet cell, a terminal, a canvas —
/// that exposes no AT-SPI EditableText interface to fill. There is no window
/// argument because XTest always delivers to the focused window; the caller
/// focuses the target by clicking it first. `\n`/`\t` map to Return/Tab.
pub fn send_type_text_xtest(req: Request<'_>, text: &str) -> Result<()> {
    send_type_text_xtest_paced(req, text, 0)
}

/// [`send_type_text_xtest`] with the `delay_ms` contract in `pacing`.
pub fn send_type_text_xtest_paced(req: Request<'_>, text: &str, delay_ms: u64) -> Result<()> {
    let (conn, _) = connect_x11_for_input(req)?;
    type_text_xtest(req, &conn, text, delay_ms)
}

pub(crate) fn type_text_xtest(
    req: Request<'_>,
    conn: &RustConnection,
    text: &str,
    delay_ms: u64,
) -> Result<()> {
    type_text_on(req, conn, None, text, delay_ms)
}

pub(super) fn type_text_on(
    req: Request<'_>,
    conn: &RustConnection,
    target: Option<Window>,
    text: &str,
    delay_ms: u64,
) -> Result<()> {
    let mut sent = 0usize;
    let prev_gap = Cell::new(Duration::ZERO);
    let mapping = conn.get_keyboard_mapping(8, 248)?.reply()?;
    let per = mapping.keysyms_per_keycode;
    let batches = x11_text_plan::plan_text_batches(text, per, &mapping.keysyms)?;
    // XSendEvent encodes Shift in the event. Only real XTest keys
    // depend on the current keyboard lock and modifier assignments.
    enum Delivery<'a> {
        Window(Window),
        XTest {
            shift: u8,
            // Fields drop in declaration order: restore Caps Lock before
            // restoring latched and locked modifiers.
            _caps: Option<CapsLockOff<'a>>,
            _modifiers: Option<ModifiersOff<'a>>,
        },
    }
    let delivery = if let Some(window) = target {
        Delivery::Window(window)
    } else {
        let modmap = conn.get_modifier_mapping()?.reply()?;
        let kpm = modmap.keycodes_per_modifier() as usize;
        let shift = modmap
            .keycodes
            .iter()
            .take(kpm)
            .copied()
            .find(|&k| k != 0)
            .unwrap_or(50);
        // Clear latches first: the Caps Lock check reads the core state, which
        // counts a latched Lock as on.
        let modifiers = ModifiersOff::engage(req, conn, &modmap, &mapping)?;
        let caps =
            CapsLockOff::engage(req, conn, modmap.keycodes.get(kpm..2 * kpm).unwrap_or(&[]))?;
        Delivery::XTest {
            shift,
            _caps: caps,
            _modifiers: modifiers,
        }
    };
    let client = RefCell::new(TextClient::new(req, conn, target));
    x11_text_plan::run_planned_batches(
        batches,
        text.chars().count(),
        |bindings| client.borrow_mut().bind_batch(per, bindings),
        |()| {
            client.borrow_mut().wait_after_bind();
            Ok(())
        },
        |key, has_extended| {
            if key.flush_before {
                conn.get_input_focus()?.reply()?;
                pause_unless_zero(req, x11_text_plan::boundary_pause(prev_gap.get()));
            }
            client.borrow_mut().record_recipient(key.keycode);
            let delay_ms = x11_text_plan::effective_delay_ms(delay_ms, has_extended);
            match delivery {
                Delivery::XTest { shift, .. } => {
                    let mut delivered = Delivered::new(req, conn);
                    delivered.press_keys(
                        key.needs_shift
                            .then_some(shift)
                            .into_iter()
                            .chain([key.keycode]),
                    )?;
                    if !key_hold(delay_ms).is_zero() {
                        conn.flush()?;
                        pause_unless_zero(req, key_hold(delay_ms));
                    }
                    delivered.release_held()?;
                    conn.flush()?;
                    delivered.confirmed();
                }
                Delivery::Window(window) => {
                    let target = EventTarget {
                        window,
                        ..Default::default()
                    };
                    let state = if key.needs_shift {
                        KeyButMask::SHIFT
                    } else {
                        KeyButMask::default()
                    };
                    let press = target.key(
                        conn.setup().roots[0].root,
                        KEY_PRESS_EVENT,
                        key.keycode,
                        state,
                    );
                    let release = KeyReleaseEvent {
                        response_type: KEY_RELEASE_EVENT,
                        ..press
                    };
                    req.send(|| conn.send_event(false, window, EventMask::KEY_PRESS, press))?;
                    conn.flush()?;
                    pause_unless_zero(req, key_hold(delay_ms));
                    conn.send_event(false, window, EventMask::KEY_RELEASE, release)?;
                    conn.flush()?;
                }
            }
            client.borrow_mut().borrowed.mark_sent(key.keycode);
            let gap = Duration::from_millis(delay_ms);
            pause_unless_zero(req, gap);
            prev_gap.set(gap);
            sent += 1;
            if is_batched(delay_ms) && sent.is_multiple_of(BATCH_UNITS) {
                // Bound what the server and client have queued before sending more.
                conn.get_input_focus()?.reply()?;
            }
            Ok(())
        },
        |()| {
            prev_gap.set(Duration::ZERO);
            client.borrow_mut().release()
        },
    )?;
    drop(delivery);
    // The server must process the final release before this connection closes.
    conn.get_input_focus()?.reply()?;
    Ok(())
}

pub(super) struct TextClient<'a> {
    pub(super) req: Request<'a>,
    pub(super) conn: &'a RustConnection,
    pub(super) target: Option<Window>,
    pub(super) borrowed: BorrowedKeycodes<'a>,
    pub(super) bound_at: Option<Instant>,
    pub(super) sent: Vec<Window>,
    pub(super) unanswered: Vec<Window>,
}

impl<'a> TextClient<'a> {
    pub(super) fn new(req: Request<'a>, conn: &'a RustConnection, target: Option<Window>) -> Self {
        Self {
            req,
            conn,
            target,
            borrowed: BorrowedKeycodes::new(Vec::new()),
            bound_at: None,
            sent: Vec::new(),
            unanswered: Vec::new(),
        }
    }

    pub(super) fn adopt_guards(&mut self, guards: Vec<RemappedKeycode<'a>>) {
        if guards.is_empty() {
            return;
        }
        self.borrowed.extend(guards);
        self.bound_at = Some(Instant::now());
    }

    pub(super) fn bind_batch(
        &mut self,
        per: u8,
        bindings: &[x11_text_plan::SpareBinding],
    ) -> Result<()> {
        if bindings.is_empty() {
            return Ok(());
        }
        let conn = self.conn;
        let runs = x11_text_plan::group_bind_runs(per, bindings);
        let mut by_keycode: HashMap<u8, &x11_text_plan::SpareBinding> =
            bindings.iter().map(|b| (b.keycode, b)).collect();
        let mut cookies = Vec::with_capacity(runs.len());
        for run in &runs {
            let cookie = conn.change_keyboard_mapping(
                run.keycode_count,
                run.first_keycode,
                run.keysyms_per_keycode,
                &run.keysyms,
            )?;
            // Register restore guards immediately after sending each request so
            // a later failure or panic restores every run already queued.
            let start = u16::from(run.first_keycode);
            let end = start + u16::from(run.keycode_count);
            for kc in start..end {
                if let Some(binding) = by_keycode.remove(&(kc as u8)) {
                    self.borrowed.push(RemappedKeycode {
                        req: self.req,
                        conn,
                        keycode: binding.keycode,
                        keysyms_per_keycode: per,
                        original_keysyms: binding.original_keysyms.clone(),
                        restored: false,
                    });
                }
            }
            cookies.push(cookie);
        }
        for cookie in cookies {
            cookie.check()?;
        }
        self.bound_at = Some(Instant::now());
        Ok(())
    }

    /// Sync the current recipient window (and any window focus shifts to while
    /// waiting, up to [`x11_text_plan::MAX_BIND_SYNC_WINDOWS`]) after binding
    /// spare keycodes, then wait out the remainder of
    /// [`SPARE_KEYCODE_BIND_SETTLE`] so secondary X11 connections (such as
    /// Chromium's GTK `GdkDisplay` and `ibus-x11`) also observe
    /// `MappingNotify` before the first key event is emitted.
    pub(super) fn wait_after_bind(&mut self) {
        let mut synced = Vec::new();
        while synced.len() < x11_text_plan::MAX_BIND_SYNC_WINDOWS {
            let Some(window) = self.recipient() else {
                break;
            };
            if synced.contains(&window) {
                break;
            }
            synced.push(window);
            self.ping(window);
        }
        if let Some(bound_at) = self.bound_at.take() {
            pause_unless_zero(
                self.req,
                SPARE_KEYCODE_BIND_SETTLE.saturating_sub(bound_at.elapsed()),
            );
        }
    }

    pub(super) fn recipient(&self) -> Option<Window> {
        self.target.or_else(|| {
            let cookie = self.conn.get_input_focus().ok()?;
            cookie.reply().ok().map(|reply| reply.focus)
        })
    }

    pub(super) fn record_recipient(&mut self, keycode: u8) {
        if !self.borrowed.contains(keycode) {
            return;
        }
        if let Some(window) = self.recipient() {
            if !self.sent.contains(&window) {
                self.sent.push(window);
            }
        }
    }

    pub(super) fn ping(&mut self, window: Window) {
        if self.unanswered.contains(&window) {
            return;
        }
        if sync_client(self.conn, Some(window)) == ClientSync::Unanswered {
            self.unanswered.push(window);
        }
    }

    pub(super) fn release(&mut self) -> bool {
        let sent = std::mem::take(&mut self.sent);
        for &window in &sent {
            self.ping(window);
        }
        self.bound_at = None;
        self.borrowed.restore();
        let unanswered = std::mem::take(&mut self.unanswered);
        !sent.iter().any(|window| unanswered.contains(window))
    }
}

impl Drop for TextClient<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod spare_keycode_restore_tests {
    use super::*;
    use crate::test_env::{self, Xvfb};
    use x11rb::protocol::xtest::ConnectionExt as _;
    use x11rb::protocol::Event;
    use x11rb::wrapper::ConnectionExt as _;

    const TEXT: &str = "\u{4e2d}\u{6587}\u{8f93}\u{5165}\u{6cd5}\u{6d4b}\u{8bd5}";

    #[test]
    #[ignore = "starts its own Xvfb"]
    fn a_client_without_ping_looks_its_spare_keycodes_up_before_they_are_restored() {
        assert_eq!(type_into_a_late_reader(false, SPARE_KEYCODE_IDLE / 3), TEXT);
    }

    #[test]
    #[ignore = "starts its own Xvfb"]
    fn a_client_that_answers_the_ping_before_its_lookups_still_reads_them() {
        assert_eq!(type_into_a_late_reader(true, SPARE_KEYCODE_IDLE / 3), TEXT);
    }

    /// The known limit: nothing proves a client has looked its keys up, so
    /// one slower than the idle window reads the restored keymap.
    #[test]
    #[ignore = "starts its own Xvfb"]
    fn a_client_that_looks_up_after_the_idle_window_reads_no_symbol() {
        let typed = type_into_a_late_reader(false, SPARE_KEYCODE_IDLE * 3);
        assert_eq!(typed, "?".repeat(TEXT.chars().count()));
    }

    fn type_into_a_late_reader(answers_ping: bool, lookup_after: Duration) -> String {
        let server = Xvfb::start();
        let (reader, root) = server.connect();
        let win = test_env::window(
            &reader,
            root,
            &CreateWindowAux::new().event_mask(EventMask::KEY_PRESS),
        );
        if answers_ping {
            let atom = |name: &str| {
                reader
                    .intern_atom(false, name.as_bytes())
                    .unwrap()
                    .reply()
                    .unwrap()
                    .atom
            };
            let (protocols, ping) = (atom("WM_PROTOCOLS"), atom("_NET_WM_PING"));
            reader
                .change_property32(PropMode::REPLACE, win, protocols, AtomEnum::ATOM, &[ping])
                .unwrap();
        }
        reader.map_window(win).unwrap();
        reader
            .set_input_focus(InputFocus::PARENT, win, 0u32)
            .unwrap();
        reader.get_input_focus().unwrap().reply().unwrap();

        let count = TEXT.chars().count();
        let typed = std::thread::spawn(move || {
            let mut keys = Vec::new();
            let mut ready: Option<Instant> = None;
            let deadline = Instant::now() + Duration::from_secs(5);
            while ready.is_none_or(|at| at.elapsed() < lookup_after) {
                assert!(
                    Instant::now() < deadline,
                    "the reader saw {} of {count} keys and was not ready within 5 s",
                    keys.len()
                );
                let Some(event) = reader.poll_for_event().unwrap() else {
                    sleep(Duration::from_millis(1));
                    continue;
                };
                match event {
                    Event::KeyPress(press) => {
                        keys.push(press.detail);
                        if !answers_ping && keys.len() == count {
                            ready = Some(Instant::now());
                        }
                    }
                    Event::ClientMessage(mut pong) if answers_ping => {
                        pong.response_type = CLIENT_MESSAGE_EVENT;
                        pong.window = root;
                        let mask =
                            EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT;
                        reader.send_event(false, root, mask, pong).unwrap();
                        reader.flush().unwrap();
                        if keys.len() == count && ready.is_none() {
                            ready = Some(Instant::now());
                        }
                    }
                    _ => {}
                }
            }
            keys.iter()
                .map(|&keycode| {
                    let keysym = reader
                        .get_keyboard_mapping(keycode, 1)
                        .unwrap()
                        .reply()
                        .unwrap()
                        .keysyms[0];
                    let ch = char::from_u32(keysym.wrapping_sub(0x0100_0000));
                    ch.unwrap_or('?')
                })
                .collect::<String>()
        });

        let (conn, _) = server.connect();
        let mapping = conn.get_keyboard_mapping(8, 248).unwrap().reply().unwrap();
        let per = mapping.keysyms_per_keycode;
        let batches = x11_text_plan::plan_text_batches(TEXT, per, &mapping.keysyms).unwrap();
        let client = RefCell::new(TextClient::new(Request::default(), &conn, None));
        x11_text_plan::run_planned_batches(
            batches,
            TEXT.chars().count(),
            |bindings| client.borrow_mut().bind_batch(per, bindings),
            |()| {
                client.borrow_mut().wait_after_bind();
                Ok(())
            },
            |key, has_extended| {
                client.borrow_mut().record_recipient(key.keycode);
                let delay_ms = x11_text_plan::effective_delay_ms(0, has_extended);
                assert_eq!(delay_ms, KEY_DELAY_MS);
                for kind in [KEY_PRESS_EVENT, KEY_RELEASE_EVENT] {
                    conn.xtest_fake_input(kind, key.keycode, 0, x11rb::NONE, 0, 0, 0)?;
                }
                conn.flush()?;
                client.borrow_mut().borrowed.mark_sent(key.keycode);
                pause_unless_zero(
                    Request::default(),
                    key_hold(delay_ms) + Duration::from_millis(delay_ms),
                );
                Ok(())
            },
            |()| client.borrow_mut().release(),
        )
        .unwrap();

        typed.join().unwrap()
    }
}

#[cfg(test)]
mod xtest_typing_modifier_tests {
    use super::*;
    use crate::test_env::{self, Xvfb};
    use x11rb::protocol::xtest::ConnectionExt as _;
    use x11rb::protocol::Event;

    /// The first keycode of modifier `index` in the server's modifier map.
    fn modifier_keycode(conn: &RustConnection, index: usize) -> u8 {
        let modmap = conn.get_modifier_mapping().unwrap().reply().unwrap();
        let per = modmap.keycodes_per_modifier() as usize;
        modmap.keycodes[index * per..(index + 1) * per]
            .iter()
            .copied()
            .find(|&keycode| keycode != 0)
            .unwrap()
    }

    /// Press Caps Lock, and return its keycode.
    fn lock_caps(conn: &RustConnection) -> u8 {
        let lock = modifier_keycode(conn, 1);
        for kind in [KEY_PRESS_EVENT, KEY_RELEASE_EVENT] {
            conn.xtest_fake_input(kind, lock, 0, x11rb::NONE, 0, 0, 0)
                .unwrap();
        }
        conn.get_input_focus().unwrap().reply().unwrap();
        lock
    }

    fn locked(conn: &RustConnection, root: Window) -> bool {
        let mask = conn.query_pointer(root).unwrap().reply().unwrap().mask;
        mask.contains(KeyButMask::LOCK)
    }

    #[test]
    #[ignore = "starts its own Xvfb"]
    fn xtest_typing_keeps_case_under_caps_lock() {
        let server = Xvfb::start();
        let (conn, root) = server.connect();
        let win = test_env::window(
            &conn,
            root,
            &CreateWindowAux::new().event_mask(EventMask::KEY_PRESS),
        );
        conn.map_window(win).unwrap();
        conn.set_input_focus(InputFocus::PARENT, win, 0u32).unwrap();
        let lock = lock_caps(&conn);
        assert!(locked(&conn, root));

        type_text_xtest(Request::default(), &conn, "Hello é", 0).unwrap();

        let mapping = conn.get_keyboard_mapping(8, 248).unwrap().reply().unwrap();
        let per = mapping.keysyms_per_keycode as usize;
        let mut typed = String::new();
        while let Some(event) = conn.poll_for_event().unwrap() {
            let Event::KeyPress(press) = event else {
                continue;
            };
            if press.detail == lock {
                continue;
            }
            assert!(!press.state.contains(KeyButMask::LOCK));
            let syms = &mapping.keysyms[(press.detail as usize - 8) * per..];
            let alphabetic = char::from_u32(syms[0]).is_some_and(|c| c.is_ascii_lowercase());
            let shifted = press.state.contains(KeyButMask::SHIFT)
                ^ (alphabetic && press.state.contains(KeyButMask::LOCK));
            if let Some(c) =
                char::from_u32(syms[usize::from(shifted)]).filter(char::is_ascii_graphic)
            {
                typed.push(c);
            }
        }
        assert_eq!(typed, "Hello");
        assert!(locked(&conn, root));
    }

    #[test]
    #[ignore = "starts its own Xvfb"]
    fn abandoned_xtest_typing_turns_caps_lock_back_on() {
        let server = Xvfb::start();
        let _display = test_env::x11_display(&server.display);
        let (conn, root) = server.connect();
        lock_caps(&conn);
        assert!(locked(&conn, root));

        let action = action::Action::new(Duration::from_secs(60));
        let typing = {
            let action = action.clone();
            std::thread::spawn(move || {
                let req = Request::new(&action);
                send_type_text_xtest_paced(req, &"a".repeat(200), 50)
            })
        };
        let unlocked_by = std::time::Instant::now() + Duration::from_secs(2);
        while locked(&conn, root) {
            assert!(
                std::time::Instant::now() < unlocked_by,
                "the typing never turned Caps Lock off"
            );
            sleep(Duration::from_millis(20));
        }
        action.abandon();
        typing.join().unwrap().unwrap_err();
        assert!(
            locked(&conn, root),
            "the abandoned typing left Caps Lock off"
        );
    }

    /// A display of its own, with a focused window that takes key presses.
    fn focused_window() -> (Xvfb, RustConnection, Window) {
        let server = Xvfb::start();
        let (conn, root) = server.connect();
        let win = test_env::window(
            &conn,
            root,
            &CreateWindowAux::new().event_mask(EventMask::KEY_PRESS),
        );
        conn.map_window(win).unwrap();
        conn.set_input_focus(InputFocus::PARENT, win, 0u32).unwrap();
        assert!(use_xkb(&conn).unwrap());
        (server, conn, root)
    }

    fn xkb_state(conn: &RustConnection) -> x11rb::protocol::xkb::GetStateReply {
        use x11rb::protocol::xkb::{self, ConnectionExt as _};
        conn.xkb_get_state(xkb::ID::USE_CORE_KBD.into())
            .unwrap()
            .reply()
            .unwrap()
    }

    /// The state of every key press that reached the window.
    fn press_states(conn: &RustConnection) -> Vec<KeyButMask> {
        let mut states = Vec::new();
        while let Some(event) = conn.poll_for_event().unwrap() {
            if let Event::KeyPress(press) = event {
                states.push(press.state);
            }
        }
        states
    }

    #[test]
    #[ignore = "starts its own Xvfb"]
    fn xtest_typing_types_plain_keys_under_latched_and_locked_modifiers() {
        let (_server, conn, _root) = focused_window();
        let control = u16::from(ModMask::CONTROL) as u8;
        let alt = u16::from(ModMask::M1) as u8;
        latch_lock_modifiers(&conn, alt, alt, control, control)
            .unwrap()
            .check()
            .unwrap();
        let before = xkb_state(&conn);
        assert_eq!(u16::from(before.latched_mods) as u8, control);
        assert_eq!(u16::from(before.locked_mods) as u8, alt);

        type_text_xtest(Request::default(), &conn, "cv", 0).unwrap();

        let states = press_states(&conn);
        assert_eq!(states.len(), 2, "{states:?}");
        for state in states {
            assert!(
                !state.intersects(KeyButMask::CONTROL | KeyButMask::MOD1),
                "a typed key carried a modifier: {state:?}"
            );
        }
        let after = xkb_state(&conn);
        assert_eq!(u16::from(after.latched_mods) as u8, control);
        assert_eq!(u16::from(after.locked_mods) as u8, alt);
    }

    #[test]
    #[ignore = "starts its own Xvfb"]
    fn xtest_typing_refuses_while_a_modifier_key_is_held() {
        let (_server, conn, _root) = focused_window();
        let control = modifier_keycode(&conn, 2);
        conn.xtest_fake_input(KEY_PRESS_EVENT, control, 0, x11rb::NONE, 0, 0, 0)
            .unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();
        press_states(&conn);

        let error = type_text_xtest(Request::default(), &conn, "c", 0).unwrap_err();

        assert_eq!(
            error.to_string(),
            "foreground_unavailable: a modifier key is held, so keys would not type what they \
             say; nothing was typed"
        );
        conn.get_input_focus().unwrap().reply().unwrap();
        assert_eq!(press_states(&conn), []);
        conn.xtest_fake_input(KEY_RELEASE_EVENT, control, 0, x11rb::NONE, 0, 0, 0)
            .unwrap();
    }
}

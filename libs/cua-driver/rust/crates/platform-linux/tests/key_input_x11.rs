// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

#![cfg(target_os = "linux")]

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use platform_linux::input::{
    send_click, send_key, send_key_at, send_key_xtest, send_type_text, send_type_text_with_delay,
    send_type_text_xtest, send_type_text_xtest_paced, TypePacing,
};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

/// Connects to the test display while one connection stays open for the
/// whole test binary. An X server started without `-noreset` (plain
/// `xvfb-run`) resets when its last client disconnects and drops a connection
/// that arrives during the reset, so without this the connection setup of the
/// test that runs after another one closed everything could read EOF or
/// ECONNRESET.
fn connect() -> Result<(RustConnection, usize)> {
    static KEEP_DISPLAY: OnceLock<RustConnection> = OnceLock::new();
    if KEEP_DISPLAY.get().is_none() {
        let _ = KEEP_DISPLAY.set(x11rb::connect(None)?.0);
    }
    Ok(x11rb::connect(None)?)
}

fn event_window(
    conn: &RustConnection,
    parent: Window,
    x: i16,
    y: i16,
    event_mask: EventMask,
) -> Result<Window> {
    let window = conn.generate_id()?;
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        window,
        parent,
        x,
        y,
        200,
        100,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new()
            .override_redirect(1)
            .event_mask(event_mask),
    )?
    .check()?;
    conn.map_window(window)?.check()?;
    let attributes = conn.get_window_attributes(window)?.reply()?;
    assert_eq!(attributes.map_state, MapState::VIEWABLE);
    assert_eq!(attributes.your_event_mask, event_mask);
    Ok(window)
}

fn input_window(conn: &RustConnection, parent: Window, x: i16, y: i16) -> Result<Window> {
    let window = event_window(
        conn,
        parent,
        x,
        y,
        EventMask::KEY_PRESS | EventMask::KEY_RELEASE,
    )?;
    let attributes = conn.get_window_attributes(window)?.reply()?;
    assert!(attributes.your_event_mask.contains(EventMask::KEY_PRESS));
    assert!(attributes.your_event_mask.contains(EventMask::KEY_RELEASE));
    Ok(window)
}

fn keyboard_events(conn: &RustConnection, expected: usize) -> Result<Vec<(bool, KeyPressEvent)>> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut events = Vec::new();
    while events.len() < expected {
        if Instant::now() >= deadline {
            bail!("received {} of {expected} keyboard events", events.len());
        }
        match conn.poll_for_event()? {
            Some(Event::KeyPress(event)) => events.push((true, event)),
            Some(Event::KeyRelease(event)) => events.push((false, event)),
            Some(Event::Error(error)) => bail!("X11 observer error: {error:?}"),
            _ => std::thread::sleep(Duration::from_millis(1)),
        }
    }
    Ok(events)
}

fn assert_key(conn: &RustConnection, event: &KeyPressEvent, keysym: u32) -> Result<()> {
    let mapping = conn.get_keyboard_mapping(event.detail, 1)?.reply()?;
    assert!(
        mapping.keysyms.contains(&keysym),
        "expected keysym {keysym:#x}, received keycode {}",
        event.detail
    );
    Ok(())
}

fn assert_no_button_events(conn: &RustConnection, label: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_millis(100);
    while Instant::now() < deadline {
        match conn.poll_for_event()? {
            Some(Event::ButtonPress(event)) => {
                bail!("{label} unexpectedly received ButtonPress: {event:?}")
            }
            Some(Event::ButtonRelease(event)) => {
                bail!("{label} unexpectedly received ButtonRelease: {event:?}")
            }
            Some(Event::Error(error)) => bail!("{label} X11 error: {error:?}"),
            _ => std::thread::sleep(Duration::from_millis(1)),
        }
    }
    Ok(())
}

fn spare_keycodes(conn: &RustConnection) -> Result<Vec<u8>> {
    let setup = conn.setup();
    let (min, max) = (setup.min_keycode, setup.max_keycode);
    let mapping = conn.get_keyboard_mapping(min, max - min + 1)?.reply()?;
    let per = usize::from(mapping.keysyms_per_keycode);
    Ok(mapping
        .keysyms
        .chunks(per)
        .enumerate()
        .filter(|(_, keysyms)| keysyms.iter().all(|&keysym| keysym == 0))
        .map(|(index, _)| min + index as u8)
        // The virtual keyboard's warm-up key is never borrowed.
        .filter(|&keycode| keycode != 248)
        .collect())
}

fn focused_input_window(conn: &RustConnection, screen: usize) -> Result<Window> {
    let window = input_window(conn, conn.setup().roots[screen].root, 0, 0)?;
    conn.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)?;
    assert_eq!(conn.get_input_focus()?.reply()?.focus, window);
    Ok(window)
}

#[test]
#[ignore = "requires an isolated X11 display"]
fn background_click_delivers_complete_sequence_to_press_recipient_without_focus_change(
) -> Result<()> {
    let (owner, screen) = connect()?;
    let root = owner.setup().roots[screen].root;
    let target = event_window(&owner, root, 0, 0, EventMask::NO_EVENT)?;
    let leaf = event_window(&owner, target, 20, 20, EventMask::NO_EVENT)?;
    let sentinel = event_window(&owner, root, 400, 0, EventMask::NO_EVENT)?;

    let (press_observer, _) = connect()?;
    press_observer
        .change_window_attributes(
            target,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::BUTTON_PRESS),
        )?
        .check()?;
    let (release_observer, _) = connect()?;
    release_observer
        .change_window_attributes(
            leaf,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::BUTTON_RELEASE),
        )?
        .check()?;

    owner.set_input_focus(InputFocus::PARENT, sentinel, x11rb::CURRENT_TIME)?;
    assert_eq!(owner.get_input_focus()?.reply()?.focus, sentinel);

    send_click(Default::default(), u64::from(target), 30, 30, 1, 1)?;

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut events = Vec::new();
    while events.len() < 2 {
        if Instant::now() >= deadline {
            bail!("received {} of 2 button events", events.len());
        }
        match press_observer.poll_for_event()? {
            Some(Event::ButtonPress(event)) => events.push((true, event)),
            Some(Event::ButtonRelease(event)) => events.push((false, event)),
            Some(Event::Error(error)) => bail!("X11 press observer error: {error:?}"),
            _ => std::thread::sleep(Duration::from_millis(1)),
        }
    }

    assert!(events[0].0 && !events[1].0);
    for (_, event) in &events {
        assert_eq!(event.event, target);
        assert_ne!(event.event, leaf);
        assert_eq!((event.event_x, event.event_y), (30, 30));
        assert_ne!(
            event.response_type & 0x80,
            0,
            "expected XSendEvent delivery"
        );
    }
    assert_no_button_events(&release_observer, "release observer")?;
    assert_no_button_events(&owner, "owner")?;
    assert_eq!(owner.get_input_focus()?.reply()?.focus, sentinel);
    Ok(())
}

/// Run on a disposable display: these tests change keyboard focus.
/// xvfb-run -a cargo test -p platform-linux --test key_input_x11 -- --ignored --test-threads=1
#[test]
#[ignore = "requires an isolated X11 display with XTEST"]
fn xtest_key_taps_have_a_delivered_hold_interval() -> Result<()> {
    let (conn, screen) = connect()?;
    let window = input_window(&conn, conn.setup().roots[screen].root, 0, 0)?;
    conn.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)?;
    assert_eq!(conn.get_input_focus()?.reply()?.focus, window);

    for modifiers in [vec![], vec!["ctrl"]] {
        send_key_xtest(Default::default(), "up", &modifiers)?;
        let expected = if modifiers.is_empty() { 2 } else { 4 };
        let events = keyboard_events(&conn, expected)?;
        let press_index = usize::from(!modifiers.is_empty());
        let (pressed, press) = events[press_index];
        let (released, release) = events[press_index + 1];
        assert!(pressed && !released);
        assert_eq!(press.detail, release.detail);
        assert_eq!(press.event, window);
        assert_key(&conn, &press, 0xff52)?;

        // XTEST timestamps come from the server, so delayed test-thread
        // scheduling cannot make a buffered press/release pair look held.
        let held_ms = release.time.wrapping_sub(press.time);
        eprintln!("Up modifiers={modifiers:?}: delivered hold={held_ms} ms");
        assert!(
            held_ms >= 5,
            "key-down and key-up arrived only {held_ms} ms apart"
        );

        if !modifiers.is_empty() {
            assert!(events[0].0 && !events[3].0);
            assert_eq!(events[0].1.detail, events[3].1.detail);
            assert!(press.state.contains(KeyButMask::CONTROL));
            assert!(release.state.contains(KeyButMask::CONTROL));
        }
        let keymap = conn.query_keymap()?.reply()?;
        for (_, event) in &events {
            let keycode = usize::from(event.detail);
            assert_eq!(keymap.keys[keycode / 8] & (1 << (keycode % 8)), 0);
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires an isolated X11 display"]
fn background_keys_deliver_complete_sequences_without_changing_focus() -> Result<()> {
    let (conn, screen) = connect()?;
    let root = conn.setup().roots[screen].root;
    let target = input_window(&conn, root, 0, 0)?;
    let child = input_window(&conn, target, 20, 20)?;
    let sentinel = input_window(&conn, root, 400, 0)?;
    conn.set_input_focus(InputFocus::PARENT, sentinel, x11rb::CURRENT_TIME)?;
    assert_eq!(conn.get_input_focus()?.reply()?.focus, sentinel);

    for coordinate_target in [false, true] {
        for modifiers in [vec![], vec!["ctrl"]] {
            let destination = if coordinate_target { child } else { target };
            if coordinate_target {
                send_key_at(
                    Default::default(),
                    u64::from(target),
                    30,
                    30,
                    "up",
                    &modifiers,
                )?;
            } else {
                send_key(Default::default(), u64::from(target), "up", &modifiers)?;
            }
            let modified = !modifiers.is_empty();
            let events = keyboard_events(&conn, if modified { 4 } else { 2 })?;
            let press_index = usize::from(modified);
            for (_, event) in &events {
                assert_eq!(event.event, destination);
                assert_ne!(
                    event.response_type & 0x80,
                    0,
                    "expected XSendEvent delivery"
                );
            }
            assert!(events[press_index].0 && !events[press_index + 1].0);
            assert_key(&conn, &events[press_index].1, 0xff52)?;
            assert_eq!(
                events[press_index].1.detail,
                events[press_index + 1].1.detail
            );
            if modified {
                assert!(events[0].0 && !events[3].0);
                assert_key(&conn, &events[0].1, 0xffe3)?;
                assert_eq!(events[0].1.detail, events[3].1.detail);
                assert!(events[1].1.state.contains(KeyButMask::CONTROL));
                assert!(events[2].1.state.contains(KeyButMask::CONTROL));
            }
            assert_eq!(conn.get_input_focus()?.reply()?.focus, sentinel);
        }
    }

    send_type_text(Default::default(), u64::from(target), "az")?;
    let events = keyboard_events(&conn, 4)?;
    for (pair, keysym) in events.chunks_exact(2).zip([u32::from('a'), u32::from('z')]) {
        assert!(pair[0].0 && !pair[1].0);
        assert_eq!(pair[0].1.event, target);
        assert_eq!(pair[1].1.event, target);
        assert_eq!(pair[0].1.detail, pair[1].1.detail);
        assert_key(&conn, &pair[0].1, keysym)?;
    }
    assert_eq!(conn.get_input_focus()?.reply()?.focus, sentinel);
    Ok(())
}

#[test]
#[ignore = "requires an isolated X11 display with XTEST"]
fn text_delivers_distinct_unmapped_keysyms_on_both_paths() -> Result<()> {
    let (conn, screen) = connect()?;
    let window = focused_input_window(&conn, screen)?;
    let before = conn.get_keyboard_mapping(8, 248)?.reply()?;
    let expected = [0x01004f60, 0x0100597d];
    for keysym in expected {
        assert!(!before.keysyms.contains(&keysym));
    }
    for xtest in [false, true] {
        std::thread::scope(|scope| -> Result<()> {
            let sender = scope.spawn(move || {
                // Paced: the test reads each key's keysym from the server's
                // keymap while the keycode is still borrowed, so it needs the
                // time between keys that batched delivery no longer takes.
                if xtest {
                    send_type_text_xtest_paced(
                        Default::default(),
                        "你好",
                        TypePacing { delay_ms: 30 },
                    )
                } else {
                    send_type_text_with_delay(Default::default(), u64::from(window), "你好", 30)
                }
            });
            let mut keycodes = Vec::new();
            for keysym in expected {
                let events = keyboard_events(&conn, 1)?;
                assert!(events[0].0);
                assert_key(&conn, &events[0].1, keysym)?;
                keycodes.push(events[0].1.detail);
                let release = keyboard_events(&conn, 1)?;
                assert!(!release[0].0);
                assert_eq!(release[0].1.detail, events[0].1.detail);
            }
            assert_ne!(keycodes[0], keycodes[1]);
            sender.join().unwrap()?;
            Ok(())
        })?;
        assert_eq!(
            conn.get_keyboard_mapping(8, 248)?.reply()?.keysyms,
            before.keysyms
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires an isolated X11 display with XTEST"]
fn xtest_text_holds_each_key_on_a_borrowed_keycode() -> Result<()> {
    let (conn, screen) = connect()?;
    focused_input_window(&conn, screen)?;
    send_type_text_xtest(Default::default(), "a你")?;
    let events = keyboard_events(&conn, 4)?;
    let held = |pair: &[(bool, KeyPressEvent)]| {
        assert!(pair[0].0 && !pair[1].0);
        pair[1].1.time.wrapping_sub(pair[0].1.time)
    };
    // Batched text sends an in-map key's press and release together. A key
    // on a borrowed keycode is held, so the client is not handed a backlog.
    // XTEST timestamps come from the server.
    assert!(
        held(&events[2..]) >= 5,
        "borrowed key held {} ms",
        held(&events[2..])
    );
    Ok(())
}

#[test]
#[ignore = "requires an isolated X11 display with XTEST"]
fn xtest_text_restores_the_spare_keycodes_it_borrows() -> Result<()> {
    let (conn, screen) = connect()?;
    focused_input_window(&conn, screen)?;
    let before = spare_keycodes(&conn)?;
    assert!(!before.is_empty(), "the test display has no spare keycode");
    for text in ["\u{4f60}", "\u{597d}", "\u{4e16}"] {
        send_type_text_xtest(Default::default(), text)?;
        keyboard_events(&conn, 2)?;
        assert_eq!(spare_keycodes(&conn)?, before, "after typing {text}");
    }
    Ok(())
}

/// With no spare keycode left, a character missing from the keymap cannot be
/// typed, and type_text must say so instead of reporting success.
#[test]
#[ignore = "requires an isolated X11 display with XTEST"]
fn xtest_text_fails_when_no_spare_keycode_is_left() -> Result<()> {
    let (conn, screen) = connect()?;
    let window = focused_input_window(&conn, screen)?;
    let spare = spare_keycodes(&conn)?;
    let per = conn
        .get_keyboard_mapping(spare[0], 1)?
        .reply()?
        .keysyms_per_keycode;
    let bind = |keysym: u32| -> Result<()> {
        for &keycode in &spare {
            conn.change_keyboard_mapping(1, keycode, per, &vec![keysym; usize::from(per)])?;
        }
        conn.get_input_focus()?.reply()?;
        Ok(())
    };
    bind(0x7e1)?;
    let results = [
        send_type_text_xtest(Default::default(), "ab\u{4f60}"),
        send_type_text(Default::default(), u64::from(window), "ab\u{4f60}"),
    ];
    bind(0)?;
    for result in results {
        let error = result.expect_err("typing without a spare keycode reported success");
        assert!(
            error.to_string().starts_with("typed 0 of 3 characters"),
            "{error:#}"
        );
    }
    let deadline = Instant::now() + Duration::from_millis(100);
    while Instant::now() < deadline {
        match conn.poll_for_event()? {
            Some(Event::KeyPress(_)) | Some(Event::KeyRelease(_)) => {
                bail!("failed text delivery changed the target")
            }
            Some(Event::Error(error)) => bail!("X11 observer error: {error:?}"),
            _ => std::thread::sleep(Duration::from_millis(1)),
        }
    }
    Ok(())
}

/// Text with more distinct characters missing from the keymap than there are
/// spare keycodes is typed in batches that reuse the spare keycodes.
#[test]
#[ignore = "requires an isolated X11 display with XTEST"]
fn text_types_more_distinct_unmapped_characters_than_spare_keycodes() -> Result<()> {
    let (conn, screen) = connect()?;
    let window = focused_input_window(&conn, screen)?;
    let spare = spare_keycodes(&conn)?;
    let (&free, taken) = spare
        .split_last()
        .expect("the test display has no spare keycode");
    let per = conn
        .get_keyboard_mapping(free, 1)?
        .reply()?
        .keysyms_per_keycode;
    let bind = |keysym: u32| -> Result<()> {
        for &keycode in taken {
            conn.change_keyboard_mapping(1, keycode, per, &vec![keysym; usize::from(per)])?;
        }
        conn.get_input_focus()?.reply()?;
        Ok(())
    };
    bind(0x7e1)?;
    let results = [
        send_type_text_xtest(Default::default(), "\u{4f60}\u{597d}\u{4e16}\u{4f60}"),
        send_type_text(
            Default::default(),
            u64::from(window),
            "\u{4f60}\u{597d}\u{4e16}\u{4f60}",
        ),
    ];
    bind(0)?;
    for result in results {
        result?;
        let events = keyboard_events(&conn, 8)?;
        for pair in events.chunks_exact(2) {
            assert!(pair[0].0 && !pair[1].0);
            assert_eq!((pair[0].1.detail, pair[1].1.detail), (free, free));
        }
    }
    assert_eq!(spare_keycodes(&conn)?, spare);
    Ok(())
}

#[test]
#[ignore = "requires an isolated X11 display with XTEST"]
fn xtest_text_gives_each_missing_character_its_own_keycode() -> Result<()> {
    let (conn, screen) = connect()?;
    focused_input_window(&conn, screen)?;
    let spare = spare_keycodes(&conn)?;
    assert!(
        spare.len() >= 2,
        "the test display has fewer than 2 spare keycodes"
    );
    send_type_text_xtest(Default::default(), "\u{4f60}\u{597d}\u{4f60}")?;
    let presses: Vec<u8> = keyboard_events(&conn, 6)?
        .into_iter()
        .filter(|(pressed, _)| *pressed)
        .map(|(_, event)| event.detail)
        .collect();
    assert!(
        presses.iter().all(|keycode| spare.contains(keycode)),
        "{presses:?}"
    );
    assert_ne!(presses[0], presses[1], "{presses:?}");
    assert_eq!(presses[0], presses[2], "{presses:?}");
    Ok(())
}

fn ping_window(conn: &RustConnection, screen: usize) -> Result<(Window, Atom, Atom)> {
    let root = conn.setup().roots[screen].root;
    let window = focused_input_window(conn, screen)?;
    let atom = |name: &str| -> Result<Atom> {
        Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
    };
    let (protocols, ping, active) = (
        atom("WM_PROTOCOLS")?,
        atom("_NET_WM_PING")?,
        atom("_NET_ACTIVE_WINDOW")?,
    );
    conn.change_property32(
        PropMode::REPLACE,
        window,
        protocols,
        AtomEnum::ATOM,
        &[ping],
    )?;
    conn.change_property32(PropMode::REPLACE, root, active, AtomEnum::WINDOW, &[window])?;
    conn.get_input_focus()?.reply()?;
    Ok((root, protocols, ping))
}

fn clear_active_window(conn: &RustConnection, root: Window) -> Result<()> {
    let active = conn
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")?
        .reply()?
        .atom;
    conn.delete_property(root, active)?;
    conn.get_input_focus()?.reply()?;
    Ok(())
}

fn pong(conn: &RustConnection, root: Window, protocols: Atom, data: [u32; 5]) -> Result<()> {
    let event = ClientMessageEvent::new(32, root, protocols, data);
    conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT,
        event,
    )?;
    conn.flush()?;
    Ok(())
}

fn keysyms_of(conn: &RustConnection, keycode: u8) -> Result<Vec<u32>> {
    Ok(conn.get_keyboard_mapping(keycode, 1)?.reply()?.keysyms)
}

struct Typed {
    result: Result<()>,
    pings: Vec<[u32; 5]>,
    presses: Vec<u8>,
    elapsed: Duration,
}

fn type_with_pings(
    conn: &RustConnection,
    text: &'static str,
    protocols: Atom,
    ping: Atom,
    mut on_press: impl FnMut(u8) -> Result<()>,
    mut on_ping: impl FnMut([u32; 5], &[u8]) -> Result<()>,
) -> Result<Typed> {
    let start = Instant::now();
    let typing = std::thread::spawn(move || send_type_text_xtest(Default::default(), text));
    let deadline = start + Duration::from_secs(5);
    let (mut pings, mut presses) = (Vec::new(), Vec::new());
    while !typing.is_finished() && Instant::now() < deadline {
        match conn.poll_for_event()? {
            Some(Event::KeyPress(event)) => {
                presses.push(event.detail);
                on_press(event.detail)?;
            }
            Some(Event::ClientMessage(event))
                if event.type_ == protocols && event.data.as_data32()[0] == ping =>
            {
                let data = event.data.as_data32();
                pings.push(data);
                on_ping(data, &presses)?;
            }
            Some(Event::Error(error)) => bail!("X11 observer error: {error:?}"),
            _ => std::thread::sleep(Duration::from_millis(1)),
        }
    }
    let result = typing.join().expect("typing thread panicked");
    let elapsed = start.elapsed();
    conn.get_input_focus()?.reply()?;
    while let Some(event) = conn.poll_for_event()? {
        if let Event::KeyPress(event) = event {
            presses.push(event.detail);
        }
    }
    Ok(Typed {
        result,
        pings,
        presses,
        elapsed,
    })
}

const NI: u32 = 0x0100_4f60;

#[test]
#[ignore = "requires an isolated X11 display with XTEST"]
fn xtest_text_restores_a_borrowed_keycode_only_after_the_client_answers_a_ping() -> Result<()> {
    let (conn, screen) = connect()?;
    let (root, protocols, ping) = ping_window(&conn, screen)?;
    let before = spare_keycodes(&conn)?;
    let typed = type_with_pings(
        &conn,
        "\u{4f60}",
        protocols,
        ping,
        |_| Ok(()),
        |data, presses| {
            std::thread::sleep(Duration::from_millis(200));
            if let Some(&keycode) = presses.last() {
                assert!(
                    keysyms_of(&conn, keycode)?.contains(&NI),
                    "keycode {keycode} restored before the pong"
                );
            }
            pong(&conn, root, protocols, data)
        },
    )?;
    clear_active_window(&conn, root)?;
    typed.result?;
    assert_eq!(typed.presses.len(), 1, "{:?}", typed.presses);
    assert_eq!(
        typed.pings.len(),
        2,
        "a ping after the binding and one before the restore"
    );
    assert_ne!(typed.pings[0][1], 0);
    assert_ne!(typed.pings[0][1], typed.pings[1][1], "pings share a serial");
    assert_eq!(spare_keycodes(&conn)?, before);
    Ok(())
}

#[test]
#[ignore = "requires an isolated X11 display with XTEST"]
fn xtest_text_ignores_a_late_reply_to_an_earlier_ping() -> Result<()> {
    let (conn, screen) = connect()?;
    let (root, protocols, ping) = ping_window(&conn, screen)?;
    let before = spare_keycodes(&conn)?;
    let mut earlier: Option<[u32; 5]> = None;
    let typed = type_with_pings(
        &conn,
        "\u{4f60}",
        protocols,
        ping,
        |_| Ok(()),
        |data, presses| {
            let Some(stale) = earlier else {
                earlier = Some(data);
                return pong(&conn, root, protocols, data);
            };
            pong(&conn, root, protocols, stale)?;
            std::thread::sleep(Duration::from_millis(200));
            let keycode = *presses
                .last()
                .expect("the key arrives before the last ping");
            assert!(
                keysyms_of(&conn, keycode)?.contains(&NI),
                "keycode {keycode} restored on the reply to an earlier ping"
            );
            pong(&conn, root, protocols, data)
        },
    )?;
    clear_active_window(&conn, root)?;
    typed.result?;
    assert_eq!(typed.pings.len(), 2);
    assert_eq!(spare_keycodes(&conn)?, before);
    Ok(())
}

#[test]
#[ignore = "requires an isolated X11 display with XTEST"]
fn xtest_text_restores_the_keycode_of_a_client_that_never_answers() -> Result<()> {
    let (conn, screen) = connect()?;
    let (root, protocols, ping) = ping_window(&conn, screen)?;
    let before = spare_keycodes(&conn)?;
    let typed = type_with_pings(
        &conn,
        "\u{4f60}",
        protocols,
        ping,
        |_| Ok(()),
        |_, _| Ok(()),
    )?;
    clear_active_window(&conn, root)?;
    typed.result?;
    assert_eq!(typed.presses.len(), 1, "{:?}", typed.presses);
    assert_eq!(spare_keycodes(&conn)?, before);
    assert_eq!(
        typed.pings.len(),
        1,
        "a client that missed a ping is pinged again"
    );
    assert!(
        typed.elapsed < Duration::from_millis(2500),
        "typing took {:?}",
        typed.elapsed
    );
    Ok(())
}

#[test]
#[ignore = "requires an isolated X11 display with XTEST"]
fn xtest_text_rebinds_a_spare_keycode_only_after_the_client_confirms() -> Result<()> {
    let (conn, screen) = connect()?;
    let (root, protocols, ping) = ping_window(&conn, screen)?;
    let spare = spare_keycodes(&conn)?;
    let (&free, others) = spare
        .split_last()
        .expect("the test display has no spare keycode");
    let per = conn
        .get_keyboard_mapping(free, 1)?
        .reply()?
        .keysyms_per_keycode;
    let bind = |keysym: u32| -> Result<()> {
        for &keycode in others {
            conn.change_keyboard_mapping(1, keycode, per, &vec![keysym; usize::from(per)])?;
        }
        conn.get_input_focus()?.reply()?;
        Ok(())
    };
    bind(0x7e1)?;
    let silent = type_with_pings(
        &conn,
        "\u{4f60}\u{597d}",
        protocols,
        ping,
        |_| Ok(()),
        |_, _| Ok(()),
    )?;
    let after_silent = spare_keycodes(&conn)?;
    let answered = type_with_pings(
        &conn,
        "\u{4f60}\u{597d}",
        protocols,
        ping,
        |_| Ok(()),
        |data, _| pong(&conn, root, protocols, data),
    )?;
    bind(0)?;
    clear_active_window(&conn, root)?;

    let error = silent
        .result
        .expect_err("rebound a keycode the client had not confirmed");
    assert!(
        error.to_string().starts_with("typed 1 of 2 characters"),
        "{error:#}"
    );
    assert_eq!(silent.presses, vec![free]);
    assert_eq!(after_silent, vec![free]);
    answered.result?;
    assert_eq!(answered.presses, vec![free, free]);
    assert_eq!(spare_keycodes(&conn)?, spare);
    Ok(())
}

fn take_ping(conn: &RustConnection, window: Window, protocols: Atom, ping: Atom) -> Result<()> {
    conn.change_property32(
        PropMode::REPLACE,
        window,
        protocols,
        AtomEnum::ATOM,
        &[ping],
    )?;
    conn.get_input_focus()?.reply()?;
    Ok(())
}

#[test]
#[ignore = "requires an isolated X11 display with XTEST"]
fn xtest_text_syncs_with_the_window_that_got_the_keys_after_a_focus_change() -> Result<()> {
    let (conn, screen) = connect()?;
    let (root, protocols, ping) = ping_window(&conn, screen)?;
    let first = conn.get_input_focus()?.reply()?.focus;
    let second = input_window(&conn, root, 0, 120)?;
    take_ping(&conn, second, protocols, ping)?;
    let before = spare_keycodes(&conn)?;
    let typed = type_with_pings(
        &conn,
        "\u{4f60}\u{597d}",
        protocols,
        ping,
        |_| Ok(()),
        |data, _| {
            if data[2] == first {
                conn.set_input_focus(InputFocus::PARENT, second, x11rb::CURRENT_TIME)?;
                conn.get_input_focus()?.reply()?;
            }
            pong(&conn, root, protocols, data)
        },
    )?;
    clear_active_window(&conn, root)?;
    typed.result?;
    let pinged: Vec<Window> = typed.pings.iter().map(|data| data[2]).collect();
    assert_eq!(
        pinged,
        [first, second, second],
        "a ping per binding to the focused window, then the restore waits for the window that got the keys"
    );
    assert_eq!(spare_keycodes(&conn)?, before);
    Ok(())
}

#[test]
#[ignore = "requires an isolated X11 display with XTEST"]
fn xtest_text_pings_the_ancestor_of_a_focused_child_window() -> Result<()> {
    let (conn, screen) = connect()?;
    let (root, protocols, ping) = ping_window(&conn, screen)?;
    let parent = conn.get_input_focus()?.reply()?.focus;
    let child = input_window(&conn, parent, 10, 10)?;
    conn.set_input_focus(InputFocus::PARENT, child, x11rb::CURRENT_TIME)?;
    assert_eq!(conn.get_input_focus()?.reply()?.focus, child);
    clear_active_window(&conn, root)?;
    let before = spare_keycodes(&conn)?;
    let typed = type_with_pings(
        &conn,
        "\u{4f60}",
        protocols,
        ping,
        |_| Ok(()),
        |data, _| pong(&conn, root, protocols, data),
    )?;
    typed.result?;
    assert_eq!(typed.presses.len(), 1, "{:?}", typed.presses);
    assert!(!typed.pings.is_empty());
    assert!(
        typed.pings.iter().all(|data| data[2] == parent),
        "{:?}",
        typed.pings
    );
    assert_eq!(spare_keycodes(&conn)?, before);
    Ok(())
}

#[test]
#[ignore = "requires an isolated X11 display with XTEST"]
fn xtest_text_syncs_with_the_window_that_got_the_keys_when_focus_moves_after_them() -> Result<()> {
    let (conn, screen) = connect()?;
    let (root, protocols, ping) = ping_window(&conn, screen)?;
    let first = conn.get_input_focus()?.reply()?.focus;
    let second = input_window(&conn, root, 0, 120)?;
    take_ping(&conn, second, protocols, ping)?;
    let before = spare_keycodes(&conn)?;
    let typed = type_with_pings(
        &conn,
        "\u{4f60}aaaaaaaaaa",
        protocols,
        ping,
        |_| {
            conn.set_input_focus(InputFocus::PARENT, second, x11rb::CURRENT_TIME)?;
            conn.flush()?;
            Ok(())
        },
        |data, _| pong(&conn, root, protocols, data),
    )?;
    clear_active_window(&conn, root)?;
    typed.result?;
    let pinged: Vec<Window> = typed.pings.iter().map(|data| data[2]).collect();
    assert_eq!(pinged, [first, first]);
    assert_eq!(spare_keycodes(&conn)?, before);
    Ok(())
}

struct DisplayWithoutXtest {
    server: std::process::Child,
    previous: Option<std::ffi::OsString>,
}

impl DisplayWithoutXtest {
    fn start() -> Result<(Self, RustConnection, usize)> {
        let mut server = std::process::Command::new("Xvfb")
            .args(["-displayfd", "1", "-extension", "XTEST", "-nolisten", "tcp"])
            .stdout(std::process::Stdio::piped())
            .spawn()?;
        let mut number = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(server.stdout.take().expect("piped stdout")),
            &mut number,
        )?;
        let display = format!(":{}", number.trim());
        let previous = std::env::var_os("DISPLAY");
        std::env::set_var("DISPLAY", &display);
        let (conn, screen) = x11rb::connect(Some(&display))?;
        Ok((Self { server, previous }, conn, screen))
    }
}

impl Drop for DisplayWithoutXtest {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(display) => std::env::set_var("DISPLAY", display),
            None => std::env::remove_var("DISPLAY"),
        }
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

#[test]
#[ignore = "requires Xvfb"]
fn xtest_text_syncs_before_restoring_when_sending_a_key_fails() -> Result<()> {
    let (_display, conn, screen) = DisplayWithoutXtest::start()?;
    let (root, protocols, ping) = ping_window(&conn, screen)?;
    let before = spare_keycodes(&conn)?;
    let typed = type_with_pings(
        &conn,
        "\u{4f60}",
        protocols,
        ping,
        |_| Ok(()),
        |data, _| {
            std::thread::sleep(Duration::from_millis(200));
            assert_ne!(
                spare_keycodes(&conn)?,
                before,
                "keycode restored before the pong"
            );
            pong(&conn, root, protocols, data)
        },
    )?;
    assert!(typed.result.is_err(), "typing without XTEST succeeded");
    assert!(typed.presses.is_empty(), "{:?}", typed.presses);
    assert_eq!(
        typed.pings.len(),
        2,
        "a ping after the binding and one before the restore"
    );
    assert_eq!(spare_keycodes(&conn)?, before);
    Ok(())
}

/// Counts down the keys of `events` as characters: one press and one release
/// per character, in order, each carrying the character's keysym.
fn assert_typed(conn: &RustConnection, events: &[(bool, KeyPressEvent)], text: &str) -> Result<()> {
    assert_eq!(events.len(), text.chars().count() * 2);
    for (pair, ch) in events.chunks_exact(2).zip(text.chars()) {
        assert!(pair[0].0 && !pair[1].0, "press then release for {ch:?}");
        assert_eq!(pair[0].1.detail, pair[1].1.detail);
        let keysym = match ch {
            '\n' => 0xff0d,
            '\t' => 0xff09,
            other => u32::from(other),
        };
        let mapping = conn.get_keyboard_mapping(pair[0].1.detail, 1)?.reply()?;
        assert!(
            mapping.keysyms.contains(&keysym),
            "{ch:?} -> keycode {}",
            pair[0].1.detail
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires an isolated X11 display with XTEST"]
fn xtest_text_batches_deliver_every_key_in_order() -> Result<()> {
    let (conn, screen) = connect()?;
    focused_input_window(&conn, screen)?;
    // More than one batch of 16, with Return and Tab between batches.
    // Lower case only: a capital adds Shift events to the stream.
    let text = "the quick brown fox\njumps over\tthe lazy dog 0123456789";
    send_type_text_xtest(Default::default(), text)?;
    let events = keyboard_events(&conn, text.chars().count() * 2)?;
    assert_typed(&conn, &events, text)
}

#[test]
#[ignore = "requires an isolated X11 display with XTEST"]
fn xtest_text_with_a_delay_paces_each_key() -> Result<()> {
    let (conn, screen) = connect()?;
    focused_input_window(&conn, screen)?;
    let text = "pace me";
    let started = Instant::now();
    send_type_text_xtest_paced(Default::default(), text, TypePacing { delay_ms: 25 })?;
    let elapsed = started.elapsed();
    let events = keyboard_events(&conn, text.chars().count() * 2)?;
    assert_typed(&conn, &events, text)?;
    assert!(
        elapsed >= Duration::from_millis(25 * text.chars().count() as u64),
        "paced typing took only {elapsed:?}"
    );
    Ok(())
}

#[test]
#[ignore = "requires an isolated X11 display"]
fn xsendevent_text_batches_deliver_every_key_in_order() -> Result<()> {
    let (conn, screen) = connect()?;
    let window = input_window(&conn, conn.setup().roots[screen].root, 0, 0)?;
    let text = "batched synthetic keys, over sixteen of them";
    send_type_text(Default::default(), u64::from(window), text)?;
    let events = keyboard_events(&conn, text.chars().count() * 2)?;
    assert_typed(&conn, &events, text)
}

#[test]
#[ignore = "requires an isolated X11 display with XTEST"]
fn xtest_text_remaps_grosse_contiguously_and_paces_before_non_ascii() -> Result<()> {
    let (conn, screen) = connect()?;
    focused_input_window(&conn, screen)?;
    let before = spare_keycodes(&conn)?;
    assert!(
        before.len() >= 2,
        "the test display has fewer than 2 spare keycodes"
    );
    let has_contiguous_pair = before
        .windows(2)
        .any(|pair| pair[0] > 8 && pair[1] == pair[0].saturating_add(1));
    conn.get_input_focus()?.reply()?;
    while conn.poll_for_event()?.is_some() {}

    let (events, bind_notifies, mid_notifies, restore_notifies) =
        std::thread::scope(|scope| -> Result<_> {
            let sender = scope.spawn(|| send_type_text_xtest(Default::default(), "Größe"));
            let mut key_events = Vec::new();
            let mut bind = Vec::new();
            let mut mid = Vec::new();
            let mut restore = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut record = |event: Event| -> Result<()> {
                match event {
                    Event::MappingNotify(notify) if notify.request == Mapping::KEYBOARD => {
                        let span = (notify.first_keycode, notify.count);
                        if key_events.is_empty() {
                            bind.push(span);
                        } else if key_events.len() == 12 {
                            restore.push(span);
                        } else {
                            mid.push(span);
                        }
                    }
                    Event::KeyPress(ev) => {
                        if key_events.len() == 6 {
                            assert_key(&conn, &ev, 0x00f6)?;
                        } else if key_events.len() == 8 {
                            assert_key(&conn, &ev, 0x00df)?;
                        }
                        key_events.push((true, ev));
                    }
                    Event::KeyRelease(ev) => key_events.push((false, ev)),
                    Event::Error(error) => bail!("X11 observer error: {error:?}"),
                    _ => {}
                }
                Ok(())
            };
            while !sender.is_finished() && Instant::now() < deadline {
                if let Some(event) = conn.poll_for_event()? {
                    record(event)?;
                } else {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            sender.join().expect("typing thread panicked")?;
            conn.get_input_focus()?.reply()?;
            while let Some(event) = conn.poll_for_event()? {
                record(event)?;
            }
            Ok((key_events, bind, mid, restore))
        })?;

    assert_eq!(events.len(), 12, "expected 12 events for Größe");
    assert_key(&conn, &events[1].1, u32::from('G'))?;
    assert_key(&conn, &events[4].1, u32::from('r'))?;
    assert_key(&conn, &events[10].1, u32::from('e'))?;
    assert_ne!(events[6].1.detail, events[8].1.detail);
    assert!(before.contains(&events[6].1.detail));
    assert!(before.contains(&events[8].1.detail));
    let before_non_ascii = events[6].1.time.wrapping_sub(events[5].1.time);
    let after_non_ascii = events[10].1.time.wrapping_sub(events[9].1.time);
    assert!(
        before_non_ascii >= 60,
        "gap before ö was only {before_non_ascii} ms"
    );
    assert!(
        after_non_ascii >= 60,
        "gap after ß was only {after_non_ascii} ms"
    );
    assert!(
        mid_notifies.is_empty(),
        "unexpected MappingNotify mid-string: {mid_notifies:?}"
    );
    let expand = |spans: &[(u8, u8)]| -> Vec<u8> {
        let mut out = Vec::new();
        for &(first, count) in spans {
            for kc in u16::from(first)..u16::from(first) + u16::from(count) {
                out.push(kc as u8);
            }
        }
        out.sort_unstable();
        out
    };
    let mut expected_spares = [events[6].1.detail, events[8].1.detail];
    expected_spares.sort_unstable();
    assert_eq!(expand(&bind_notifies), expected_spares);
    assert_eq!(expand(&restore_notifies), expected_spares);
    if has_contiguous_pair {
        assert_eq!(
            bind_notifies.len(),
            1,
            "expected one batched bind MappingNotify: {bind_notifies:?}"
        );
        assert_eq!(
            restore_notifies.len(),
            1,
            "expected one batched restore MappingNotify: {restore_notifies:?}"
        );
    }
    assert_eq!(spare_keycodes(&conn)?, before);
    Ok(())
}

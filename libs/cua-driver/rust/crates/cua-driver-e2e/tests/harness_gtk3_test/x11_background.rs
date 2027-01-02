// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The standard sentinel fully covers the slider. A small, independently
//! owned foreground client leaves it exposed and reports even transient
//! FocusOut events and unsolicited input on its own connection.

use super::*;
use cua_driver_testkit::observer::{DesktopObserver, NativeObserver, TargetZ};
use serde_json::json;
use x11rb::connection::Connection;
use x11rb::protocol::{xproto::*, Event};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

struct User {
    conn: RustConnection,
    root: Window,
    id: Window,
    stack: Atom,
    below: Atom,
    state: Atom,
}

impl User {
    fn open() -> Self {
        let (conn, screen) = RustConnection::connect(None).unwrap();
        let root = conn.setup().roots[screen].root;
        let id = conn.generate_id().unwrap();
        let atom = |name| conn.intern_atom(false, name).unwrap().reply().unwrap().atom;
        let mask = EventMask::FOCUS_CHANGE
            | EventMask::KEY_PRESS
            | EventMask::KEY_RELEASE
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            id,
            root,
            20,
            40,
            128,
            100,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().event_mask(mask),
        )
        .unwrap();
        conn.change_property32(
            PropMode::REPLACE,
            id,
            atom(b"_NET_WM_PID"),
            AtomEnum::CARDINAL,
            &[std::process::id()],
        )
        .unwrap();
        conn.change_property8(
            PropMode::REPLACE,
            id,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            b"User work",
        )
        .unwrap();
        let mut hints = [0; 18];
        hints[..5].copy_from_slice(&[3, 20, 40, 128, 100]); // USPosition | USSize
        conn.change_property32(
            PropMode::REPLACE,
            id,
            AtomEnum::WM_NORMAL_HINTS,
            AtomEnum::WM_SIZE_HINTS,
            &hints,
        )
        .unwrap();
        conn.map_window(id).unwrap();
        let active = atom(b"_NET_ACTIVE_WINDOW");
        conn.send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ClientMessageEvent::new(32, id, active, [2, 0, 0, 0, 0]),
        )
        .unwrap();
        conn.flush().unwrap();
        let user = Self {
            root,
            id,
            stack: atom(b"_NET_CLIENT_LIST_STACKING"),
            below: atom(b"_NET_WM_STATE_BELOW"),
            state: atom(b"_NET_WM_STATE"),
            conn,
        };
        let deadline = Instant::now() + Duration::from_secs(4);
        while user.conn.get_input_focus().unwrap().reply().unwrap().focus != id
            || user.property(root, active).first() != Some(&id)
            || user.stack().last() != Some(&id)
        {
            assert!(Instant::now() < deadline, "test client did not get focus");
            std::thread::sleep(Duration::from_millis(20));
        }
        while user.conn.poll_for_event().unwrap().is_some() {}
        user
    }

    fn property(&self, w: Window, atom: Atom) -> Vec<u32> {
        self.conn
            .get_property(false, w, atom, AtomEnum::ANY, 0, 256)
            .unwrap()
            .reply()
            .unwrap()
            .value32()
            .into_iter()
            .flatten()
            .collect()
    }

    fn stack(&self) -> Vec<Window> {
        self.property(self.root, self.stack)
    }

    fn assert_normal(&self, w: Window) {
        assert!(
            !self.property(w, self.state).contains(&self.below),
            "temporary BELOW leaked on {w}"
        );
    }

    fn observe(&self, target: TargetWindow, action: impl FnOnce()) -> Observation {
        let mut observer = DesktopObserver::new(NativeObserver::new(), target);
        let oracles = [OracleKind::Focus, OracleKind::ZOrder, OracleKind::Cursor];
        let ((), delta) = std::thread::scope(|s| {
            let (stop, done) = std::sync::mpsc::channel::<()>();
            let watch = s.spawn(move || loop {
                let stack = self.stack();
                assert_eq!(
                    stack.last(),
                    Some(&self.id),
                    "target or dialog raised: {stack:?}"
                );
                if !matches!(
                    done.recv_timeout(Duration::from_millis(3)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ) {
                    break;
                }
            });
            let result = observer.observe(&oracles, action);
            drop(stop);
            watch.join().unwrap();
            result.unwrap()
        });
        assert_eq!(delta.before.target_z, TargetZ::BackgroundVisible);
        delta.ensure_supported().unwrap();
        assert!(delta.violations().is_empty(), "{delta:?}");
        while let Some(event) = self.conn.poll_for_event().unwrap() {
            assert!(
                !matches!(
                    event,
                    Event::FocusOut(_)
                        | Event::ButtonPress(_)
                        | Event::ButtonRelease(_)
                        | Event::KeyPress(_)
                        | Event::KeyRelease(_)
                ),
                "user event {event:?}"
            );
        }
        let mut passed = delta.passed().to_vec();
        passed.push(OracleKind::NoLeakedInput);
        Observation::delivered_with_fixture_state(passed)
    }
}

fn exposed_case(
    action: &str,
    targeting: Targeting,
    route: DriverRoute,
    run: impl FnOnce(&User, &mut DaemonDriver, u32, u64),
) {
    if DisplayServer::current() != DisplayServer::X11
        || (targeting == Targeting::Px && !platform_linux::input::gtk3_drag_available())
    {
        return; // The regular GTK catalog covers other display servers.
    }
    // Xfwm4 forcibly focuses new modals. Only Openbox has the tested
    // non-activating transient policy. Both can exercise the drag.
    if targeting == Targeting::Ax {
        let (c, screen) = RustConnection::connect(None).unwrap();
        let atom = c
            .intern_atom(true, b"_OB_VERSION")
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        if atom == 0
            || c.get_property(
                false,
                c.setup().roots[screen].root,
                atom,
                AtomEnum::ANY,
                0,
                16,
            )
            .unwrap()
            .reply()
            .unwrap()
            .value
            .is_empty()
        {
            return;
        }
    }
    let case = native_background_case("gtk3", action, targeting, route);
    let label = case.cell_id.clone();
    execute_case(case, |evidence| {
        let mut driver = DaemonDriver::spawn_named(&label).expect("start Linux driver");
        *evidence = recording_evidence(driver.recording_dir());
        let feature = match targeting {
            Targeting::Ax => "CUA_GTK3_DELAYED_PROMPT",
            _ => "CUA_GTK3_DRAG_ROWS",
        };
        let (pid, id) = launch_with_env(&mut driver, &[(feature, "1")]);
        let user = User::open();
        driver.start_behavior_recording();
        user.observe(TargetWindow { pid, native_id: id }, || {
            run(&user, &mut driver, pid, id)
        })
    });
}

#[test]
#[ignore = "isolated Xvfb, Openbox and GTK3 with AT-SPI"]
fn delayed_prompt_stays_above_its_parent_and_below_the_user() {
    delayed_prompt("delayed_prompt", "set_value", "value");
}

#[test]
#[ignore = "isolated Xvfb, Openbox and GTK3 with AT-SPI"]
fn typing_into_an_editable_also_guards_the_prompt() {
    delayed_prompt("delayed_prompt_on_type", "type_text", "text");
}

fn delayed_prompt(action: &str, tool: &str, field: &str) {
    exposed_case(
        action,
        Targeting::Ax,
        DriverRoute::LinuxAtSpiValue,
        |user, driver, pid, id| {
            let before = snapshot(driver, pid, id);
            let result = driver.call(
                tool,
                json!({
                    "pid":pid, "window_id":id, "delivery_mode":"background",
                    "element_token":element_token(&before,"txt-input"), (field):"new value"
                }),
            );
            assert!(!result.is_error(), "{}", result.text());
            let stack = user.stack();
            let parent = id as Window;
            assert!(stack.len() >= 3, "dialog missing from stack: {stack:?}");
            let dialog = stack[stack.len() - 2];
            assert_eq!(stack[stack.len() - 3], parent, "{stack:?}");
            assert_eq!(
                user.property(dialog, AtomEnum::WM_TRANSIENT_FOR.into()),
                [parent]
            );
            user.assert_normal(parent);
            user.assert_normal(dialog);
            let prompt = snapshot(driver, pid, dialog.into());
            let answer = driver.call(
                "click",
                json!({
                    "pid":pid, "window_id":dialog, "delivery_mode":"background",
                    "element_token":element_token(&prompt,"Keep private")
                }),
            );
            assert!(!answer.is_error(), "{}", answer.text());
            wait_for_state(driver, pid, id, "private=True value=new value");
        },
    );
}

#[test]
#[ignore = "isolated Xvfb and GTK3 with AT-SPI"]
fn exposed_drag_has_one_press_and_one_release() {
    exposed_case(
        "exposed_drag",
        Targeting::Px,
        DriverRoute::LinuxXTest,
        |_, driver, pid, id| {
            let before = snapshot(driver, pid, id);
            let (x, y, w, h) = element_rect(driver, pid, id, &before, "sld-value");
            let result = driver.call(
                "drag",
                json!({
                    "pid":pid, "window_id":id, "delivery_mode":"background",
                    "from_x":x+w*0.05, "from_y":y+h/2., "to_x":x+w*0.9, "to_y":y+h/2.
                }),
            );
            assert!(!result.is_error(), "{}", result.text());
            let after = wait_for_state(driver, pid, id, "slider_presses=1 slider_releases=1");
            assert!(
                state_number(&after, "slider_value=").unwrap() >= 80,
                "{after}"
            );
        },
    );
}

#[test]
#[ignore = "isolated Xvfb and GTK3 with AT-SPI"]
fn native_drag_transfers_the_row_once() {
    exposed_case(
        "row_reorder",
        Targeting::Px,
        DriverRoute::LinuxXTest,
        |_, driver, pid, id| {
            let before = snapshot(driver, pid, id);
            assert!(before.tree_text().contains("order=First,Second"));
            let mut center = |name| {
                let (x, y, w, h) = element_rect(driver, pid, id, &before, name);
                (x + w / 2., y + h / 2.)
            };
            let (from_x, from_y) = center("Second");
            let (to_x, to_y) = center("First");
            let result = driver.call(
                "drag",
                json!({
                    "pid":pid, "window_id":id, "delivery_mode":"background",
                    "from_x":from_x, "from_y":from_y, "to_x":to_x, "to_y":to_y
                }),
            );
            assert!(!result.is_error(), "{}", result.text());
            wait_for_state(driver, pid, id, "order=Second,First starts=1 drops=1");
        },
    );
}

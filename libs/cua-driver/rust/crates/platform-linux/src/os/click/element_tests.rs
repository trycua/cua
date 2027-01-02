// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::super::{Aim, Target};
use super::*;
use crate::atspi::{native::window_element_membership, AtspiIdentity, InputMayHaveLanded};
use cua_driver_core::{
    agent_cursor::{set_input_origin, InputOrigin},
    cursor_hook::{set_cursor_hook_fn, CursorHookEvent},
};
use cursor_overlay::OVERLAY;
use std::sync::{Arc, Mutex};

const CHILD: &str = "CUA_TEST_CLICK_ELEMENT";

fn token(bounds: Option<(i32, i32, u32, u32)>) -> TokenElement {
    let observed = CachedElement {
        key: 10,
        identity: AtspiIdentity {
            bus_name: ":1.42".into(),
            path: "/button/9".into(),
            frame_bus_name: ":1.42".into(),
            frame_path: "/frame".into(),
        },
        object_ref: None,
        role: "button".into(),
        disabled: false,
        in_web_content: false,
        bounds,
    };
    TokenElement::new(10, observed)
}

#[test]
fn a_membership_failure_in_the_click_glide_refuses_instead_of_acting() {
    let unproven = window_element_membership(Some(0), None, || false).map(|()| (0.0, 0.0));
    let refusal = placement(unproven, 2).expect_err("refused");
    let reason = refusal.fault().unwrap().reason;
    assert_eq!(reason, Some("window_scope_unproven"));
    // Any other lookup failure only skips the cursor glide.
    let other = anyhow::anyhow!("element exposes no Component interface");
    assert_eq!(placement(Err(other), 2).unwrap(), None);
    assert_eq!(placement(Ok((10.0, 20.0)), 2).unwrap(), Some((10.0, 20.0)));
}

#[test]
fn an_action_that_may_have_landed_is_never_a_refusal() {
    let gone = token(None).object().expect_err("no D-Bus address");
    let refusal = action_refusal(3, "menu closed", gone);
    assert_eq!(refusal.code(), "stale_element_token");

    let sent = InputMayHaveLanded("doAction failed: raised after acting".into());
    let landed = action_refusal(4, "menu closed", sent.into());
    let fault = landed.fault().unwrap();
    assert_eq!(fault.effect, Effect::Uncertain);
    assert!(fault.escalation.is_none());

    // An action that failed before it was sent keeps the bounds refusal.
    let unsent = anyhow::anyhow!("element has no Action interface");
    let refusal = action_refusal(4, "menu closed", unsent);
    assert!(refusal.is(RefusalCode::ElementNotVisible));
}

#[test]
fn an_element_click_moves_the_cursor_and_skips_empty_bounds() {
    if std::env::var_os(CHILD).is_none() {
        let dir = tempfile::tempdir().unwrap();
        let test = "an_element_click_moves_the_cursor_and_skips_empty_bounds";
        let test = format!("os::click::element::tests::{test}");
        let mut child = crate::test_env::child(&test, dir.path());
        return crate::test_env::assert_passes(child.env(CHILD, "1"));
    }
    let events: Arc<Mutex<Vec<CursorHookEvent>>> = Arc::default();
    let sink = events.clone();
    assert!(set_cursor_hook_fn(move |event| sink
        .lock()
        .unwrap()
        .push(event)));
    OVERLAY.init(Default::default());
    OVERLAY.start(cursor_overlay::Blank::open);
    let state = crate::registry::State::new_with_overlay(true);
    let session = "probe1";
    let show = |bounds| {
        let token = token(bounds);
        let place = placement(element_screen_center(42, &token, Some(7)), 7);
        let screen = place.expect("bounds never refuse the click");
        let aim = Aim {
            xid: 7,
            press: Press {
                button: 1,
                count: 1,
                modifiers: Vec::new(),
            },
            seat: None,
            screen,
            reported_screen: screen,
            target: Target::Element {
                token: Box::new(token),
                way: Way::Act,
            },
            output: None,
        };
        aim.show(&state, session);
    };

    // A move and a press, like a click by coordinates.
    show(Some((1528, 714, 102, 44)));
    let seen: Vec<_> = events
        .lock()
        .unwrap()
        .iter()
        .map(|event| (event.cursor_id.clone(), event.x, event.y, event.pressed))
        .collect();
    let at = |pressed| (session.to_owned(), 1579.0, 736.0, pressed);
    assert_eq!(seen, [at(false), at(true)]);

    // Missing or empty bounds move nothing and revive no disabled cursor.
    state.cursor_registry.set_enabled(session, false);
    for empty in [None, Some((1300, 160, 0, 44)), Some((1300, 160, 102, 0))] {
        show(empty);
    }
    let after = state.cursor_registry.get(session).expect("session cursor");
    assert_eq!(after.position, Some((1579.0, 736.0)));
    assert!(!after.enabled);
    assert_eq!(events.lock().unwrap().len(), 2);

    // Linux input revives a disabled cursor once valid bounds exist.
    show(Some((1312, 714, 102, 44)));
    let revived = state.cursor_registry.get(session).expect("session cursor");
    assert!(revived.enabled);
    assert_eq!(revived.position, Some((1363.0, 736.0)));

    // Human-origin sessions remain suppressed from overlay rendering.
    set_input_origin("human-probe", InputOrigin::Human);
    assert!(!crate::overlay::draws_cursor("human-probe"));
}

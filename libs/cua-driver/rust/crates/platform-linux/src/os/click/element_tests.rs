// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use crate::atspi::{native::window_element_membership, AtspiIdentity, InputMayHaveLanded};
use cua_driver_core::{
    agent_cursor::{set_input_origin, InputOrigin},
    cursor_hook::{set_cursor_hook_fn, CursorHookEvent},
    desktop_state::{foreground::operation_deadline, request, Mode, Window, Worker},
    protocol::ToolResult,
};
use serde_json::{json, Value};
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

const CHILD: &str = "CUA_TEST_CLICK_ELEMENT";

/// Run `test` again in a process of its own. True in that process.
fn alone(test: &str) -> bool {
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("os::click::element::tests::{test}")])
        .env(CHILD, "1")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove(crate::desktop::ENABLE_WAYLAND_ENV)
        .output()
        .unwrap();
    let passed = String::from_utf8_lossy(&output.stdout).contains("1 passed");
    assert!(output.status.success() && passed, "{output:?}");
    false
}

fn fields(refusal: Refusal) -> Value {
    ToolResult::from(refusal).structured_content.unwrap()
}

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
    assert_eq!(refusal.code().as_deref(), Some("window_scope_unproven"));
    // Any other lookup failure only skips the cursor glide.
    let other = anyhow::anyhow!("element exposes no Component interface");
    assert_eq!(placement(Err(other), 2).unwrap(), None);
    assert_eq!(placement(Ok((10.0, 20.0)), 2).unwrap(), Some((10.0, 20.0)));
}

#[test]
fn a_gone_observed_object_refuses_as_a_stale_token() {
    let error = token(None).object().expect_err("no D-Bus address");
    let refusal = action_refusal(3, "menu closed".into(), error);
    assert_eq!(refusal.code().as_deref(), Some("stale_element_token"));
}

#[test]
fn an_action_that_may_have_landed_is_not_refused() {
    let sent = InputMayHaveLanded("doAction failed: raised after acting".into());
    let landed = fields(action_refusal(4, "menu closed".into(), sent.into()));
    assert_eq!(landed["effect"], "unverifiable");
    assert_eq!(landed["delivery"], json!({"mode": "unknown"}));
    let timed_out = fields(action_timed_out(3));
    assert_eq!(timed_out["code"], "ax_timeout");
    assert_eq!(timed_out["effect"], "unknown");
    // Nothing invites a second delivery.
    for answer in [landed, timed_out] {
        for invites in ["refusal", "escalation", "suggestion"] {
            assert!(answer.get(invites).is_none(), "{answer}");
        }
    }

    // An action that failed before it was sent keeps the bounds refusal.
    let unsent = anyhow::anyhow!("element has no Action interface");
    let refusal = action_refusal(4, "menu closed".into(), unsent);
    assert_eq!(
        refusal.code().as_deref(),
        Some("element_bounds_unavailable")
    );
}

#[test]
fn an_element_click_moves_the_cursor_and_skips_empty_bounds() {
    if !alone("an_element_click_moves_the_cursor_and_skips_empty_bounds") {
        return;
    }
    let events: Arc<Mutex<Vec<CursorHookEvent>>> = Arc::default();
    let sink = events.clone();
    assert!(set_cursor_hook_fn(move |event| sink
        .lock()
        .unwrap()
        .push(event)));
    OVERLAY.init(Default::default());
    OVERLAY.start(cursor_overlay::Blank::open);
    let state = ToolState::new_with_overlay(true);
    let session = "probe1";
    let show = |bounds| {
        let token = token(bounds);
        let place = placement(element_screen_center(42, &token, Some(7)), 7);
        let aim = Aim {
            xid: 7,
            press: Press {
                button: 1,
                count: 1,
                modifiers: Vec::new(),
            },
            place: place.expect("bounds never refuse the click"),
            token,
            way: Way::Semantic {
                seat: None,
                act: true,
            },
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

#[tokio::test]
async fn recoverable_element_ax_miss_preserves_dispatch_deadline() {
    if !alone("recoverable_element_ax_miss_preserves_dispatch_deadline") {
        return;
    }
    request(async {
        let target = Window { pid: 42, id: 7 };
        let prior = Window { pid: 99, id: 11 };
        spawn_blocking(move || {
            let worker = Worker::begin(target, prior, Mode::Background, |_| Ok(())).unwrap();
            worker.validate(|| Ok(())).unwrap();
            let inner = worker
                .run(|| Ok(Err::<(), _>(anyhow::anyhow!("no safe activation action"))))
                .expect("recoverable miss must not fail the guarded worker");
            assert!(inner.is_err());
        })
        .await
        .unwrap();

        assert!(Dispatch::current().check().is_ok());
        spawn_blocking_bounded("element click", Duration::from_secs(3), move |req| {
            assert!(req.deadline(Duration::from_secs(3)) > Instant::now() + Duration::from_secs(2));
            let fallback = Worker::begin(target, prior, Mode::Background, |_| Ok(()))?;
            fallback.validate(|| Ok(()))?;
            fallback.run(|| Ok(()))
        })
        .await
        .unwrap()
        .unwrap();

        Dispatch::current().interrupt("test cleanup");
        assert!(operation_deadline(Duration::from_secs(3)) <= Instant::now());
        let detached = tokio::task::spawn_blocking(|| operation_deadline(Duration::from_secs(3)));
        assert!(detached.await.unwrap() > Instant::now() + Duration::from_secs(2));
    })
    .await
    .unwrap();
}

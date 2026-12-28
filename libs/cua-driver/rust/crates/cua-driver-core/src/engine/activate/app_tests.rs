// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `bring_window` from the first reading to the answer, on an
//! app that is a handful of closures.

use super::*;
use crate::mcp_result::conforming_tool_result;
use serde_json::{json, Value};

const APP: WindowTarget = WindowTarget::new(42, 7);

/// Window 7 of pid 42, with nothing else on the desktop.
const FRONT: FrontView = FrontView {
    workspace_pid: Some(42),
    owner_in_front: Some(true),
    focused: Some(7),
    frontmost: Some(7),
    first_of_process: Some(7),
    visible: true,
    occluder: None,
};
/// The same window behind another app.
const BEHIND: FrontView = FrontView {
    workspace_pid: Some(9),
    owner_in_front: Some(false),
    focused: Some(8),
    frontmost: Some(900),
    ..FRONT
};

#[derive(Default)]
struct Fake {
    seen: FrontView,
    /// What the desktop shows once a window was requested.
    then: Option<FrontView>,
    active: bool,
    hidden: bool,
    /// Windows in the Dock.
    docked: Vec<u64>,
    /// How many requests to leave the Dock the app ignores.
    ignores: usize,
    /// The app does not say what is minimized.
    silent: bool,
    /// The window belongs to another app by now.
    reassigned: bool,
    /// The app and the window server accept no request.
    declines: bool,
    did: Vec<String>,
}

impl Fake {
    fn did(&mut self, step: impl ToString) -> bool {
        self.did.push(step.to_string());
        true
    }
}

impl AppFront for Fake {
    fn observe(&mut self, _: u64) -> FrontView {
        self.seen
    }
    fn frontmost(&mut self) -> bool {
        self.active
    }
    fn hidden(&mut self) -> bool {
        self.hidden
    }
    fn unhide(&mut self) {
        self.did("unhide");
    }
    fn minimized(&mut self, window: u64) -> Option<bool> {
        (!self.silent).then(|| self.docked.contains(&window))
    }
    fn unminimize(&mut self, window: u64) {
        self.did(format!("unminimize {window}"));
        match self.ignores.checked_sub(1) {
            Some(left) => self.ignores = left,
            None => self.docked.retain(|docked| *docked != window),
        }
    }
    fn make_key(&mut self, _: u64) -> bool {
        self.did("make_key")
    }
    fn request_window(&mut self, _: u64) -> Option<Requested> {
        self.did("request");
        if self.reassigned {
            return None;
        }
        self.seen = self.then.unwrap_or(self.seen);
        self.active = true;
        let accepted = !self.declines;
        Some(Requested {
            process: accepted,
            key: accepted,
            app: accepted,
        })
    }
    fn path(_: Requested, _: bool) -> &'static str {
        "requested"
    }
    fn raise(&mut self, _: u64) -> bool {
        self.did("raise")
    }
}

/// The text, the facts and whether it is an error, as a client reads them.
fn told(activation: Activation) -> (String, Value, bool) {
    let raw = serde_json::to_value(crate::wire::activation(activation)).unwrap();
    let wire = conforming_tool_result("bring_to_front", raw.clone());
    assert_eq!(wire["content"], raw["content"]);
    for (key, value) in raw["structuredContent"].as_object().unwrap() {
        assert_eq!(&wire["structuredContent"][key], value, "{key} in {wire}");
    }
    (
        raw["content"][0]["text"].as_str().unwrap().to_owned(),
        raw["structuredContent"].clone(),
        raw["isError"] == true,
    )
}

#[test]
fn a_window_that_is_in_front_is_made_key_and_not_activated_again() {
    let mut app = Fake {
        seen: FRONT,
        ..Default::default()
    };
    let done = bring_window(&mut app, APP);
    assert_eq!((done.path, done.landed), ("already_front", true));
    assert_eq!(app.did, ["make_key"]);

    for other in [
        // Another app's window lies over it.
        FrontView {
            frontmost: Some(900),
            ..FRONT
        },
        FrontView {
            focused: Some(8),
            ..FRONT
        },
        // AppKit or WindowServer holds another app active.
        FrontView {
            workspace_pid: Some(515),
            ..FRONT
        },
        FrontView {
            owner_in_front: Some(false),
            ..FRONT
        },
    ] {
        assert!(!other.already_front(APP, Minimized::default()), "{other:?}");
    }
    let sliding_into_the_dock = Minimized {
        now: Some(true),
        restored: false,
    };
    assert!(!FRONT.already_front(APP, sliding_into_the_dock));
}

#[test]
fn a_window_that_changed_hands_is_not_raised_for_one_action() {
    let mut app = Fake {
        seen: BEHIND,
        reassigned: true,
        ..Default::default()
    };
    assert!(!borrow_window(&mut app, APP));
    assert_eq!(app.did, ["request"]);

    // A window that still is the app's is raised even when nothing accepts.
    let mut app = Fake {
        seen: BEHIND,
        then: Some(FRONT),
        declines: true,
        ..Default::default()
    };
    assert!(borrow_window(&mut app, APP));
    assert_eq!(app.did, ["request", "raise"]);
}

#[test]
fn a_window_in_the_dock_is_restored_before_its_app_is_activated() {
    let mut app = Fake {
        seen: BEHIND,
        then: Some(FRONT),
        hidden: true,
        docked: vec![7],
        ..Default::default()
    };
    let done = bring_window(&mut app, APP);
    assert_eq!(app.did, ["unhide", "unminimize 7", "request", "raise"]);
    let (text, facts, error) = told(done);
    assert!(text.contains("has been restored") && !error, "{text}");
    assert_eq!(facts["path"], "requested");
    assert_eq!(facts["unminimized"], true);
}

#[test]
fn an_app_that_ignores_a_restore_is_asked_once_more_and_only_when_stuck() {
    let restore = |app: &mut Fake| restore(app, 7);
    let mut app = Fake {
        docked: vec![7],
        ignores: 1,
        ..Default::default()
    };
    let first = restore(&mut app);
    assert_eq!((first.now, first.restored), (Some(true), false));
    let second = first.unless_stuck(|| restore(&mut app).now);
    assert_eq!((second.now, second.restored), (Some(false), true));
    for settled in [second, Minimized::default()] {
        assert_eq!(settled.unless_stuck(|| panic!("asked again")), settled);
    }
    // A window that does not say it is minimized gets no request.
    for mut open in [
        Fake::default(),
        Fake {
            silent: true,
            ..Default::default()
        },
    ] {
        assert!(!restore(&mut open).restored && open.did.is_empty());
    }
}

#[test]
fn an_answer_says_what_kept_the_window_from_being_in_front() {
    let answer = |seen, docked: &[u64]| {
        let mut app = Fake {
            seen: BEHIND,
            then: Some(seen),
            docked: docked.to_vec(),
            ignores: 9,
            ..Default::default()
        };
        told(bring_window(&mut app, APP))
    };
    let covered = FrontView {
        frontmost: Some(400),
        occluder: Some(WindowTarget::new(200, 400)),
        ..FRONT
    };
    // #5385: another app's window over it does not take the focus from it.
    let (text, facts, error) = answer(covered, &[]);
    assert!(text.contains("Window 400 of pid 200 lies over part of it") && !error);
    assert_eq!(facts["exact_window_effect"]["verified"], true);
    assert_eq!(facts["front_window_id"], 400);

    let (text, facts, error) = answer(FRONT, &[7]);
    assert!(text.contains("not_minimized") && error, "{text}");
    assert_eq!(facts["code"], "foreground_unavailable");
    assert_eq!(facts["request_accepted"], true);
    let failing = json!(["front_in_process_on_display", "not_minimized"]);
    assert_eq!(facts["failing_predicates"], failing);

    let sibling = FrontView {
        first_of_process: Some(8),
        ..FRONT
    };
    // WindowServer decides which process is in front when it says so.
    let unowned = FrontView {
        owner_in_front: Some(false),
        ..FRONT
    };
    let workspace_only = FrontView {
        workspace_pid: Some(9),
        owner_in_front: None,
        ..FRONT
    };
    for seen in [sibling, unowned, workspace_only] {
        let (_, facts, error) = answer(seen, &[]);
        assert!(error && facts["activated"] == false, "{seen:?}");
        assert_eq!(facts["effect"], "none");
    }
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `bring_window` and `bring_app` from the first reading to the answer, on an
//! app that is a handful of closures.

use super::*;
use crate::mcp_result::conforming_tool_result;
use serde_json::{json, Value};

const NO_WAIT: Duration = Duration::ZERO;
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
    dock: DockScan,
    off_screen: Vec<OffScreenWindow>,
    /// From which reading on a window is visible.
    visible_at: Option<usize>,
    reads: usize,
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
            None => {
                self.docked.retain(|docked| *docked != window);
                self.visible_at = Some(0);
            }
        }
    }
    fn make_key(&mut self, _: u64) -> bool {
        self.did("make_key")
    }
    fn request_window(&mut self, _: u64) -> Requested {
        self.did("request");
        self.seen = self.then.unwrap_or(self.seen);
        self.active = true;
        Requested {
            process: true,
            key: true,
            cocoa: true,
        }
    }
    fn request_app(&mut self) -> bool {
        self.did("request")
    }
    fn raise(&mut self, _: u64) -> bool {
        self.did("raise")
    }
    fn visible(&mut self) -> usize {
        self.reads += 1;
        self.visible_at.is_some_and(|at| self.reads > at).into()
    }
    fn off_screen(&mut self) -> Vec<OffScreenWindow> {
        self.off_screen.clone()
    }
    fn scan_dock(&mut self) -> DockScan {
        DockScan {
            minimized: (self.dock.minimized.iter().copied())
                .filter(|seen| seen.window.is_none_or(|id| self.docked.contains(&id)))
                .collect(),
            ..self.dock.clone()
        }
    }
}

fn docked(window: u64, main: bool, standard: bool) -> DockedWindow {
    DockedWindow {
        window: Some(window),
        main,
        standard,
    }
}

fn scanned(minimized: Vec<DockedWindow>, open: Vec<u64>) -> DockScan {
    DockScan {
        minimized,
        open,
        complete: true,
    }
}

fn elsewhere(window: u64) -> OffScreenWindow {
    OffScreenWindow {
        window,
        on_other_space: true,
    }
}

/// The text, the facts and whether it is an error, as a client reads them.
fn told(activation: Activation) -> (String, Value, bool) {
    let target = ActivateWindow {
        pid: APP.pid.0,
        window_id: None,
        call: Default::default(),
    };
    let raw = serde_json::to_value(wire::activation(&target, activation)).unwrap();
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

fn revealed(app: &mut Fake, wait: Duration) -> (String, Value, bool) {
    let off_screen = app.off_screen.clone();
    let windows = reveal(app, &off_screen, NO_WAIT, wait, NO_WAIT);
    told(Activation::MacApp(AppActivation {
        accepted: true,
        frontmost: true,
        windows: Some(windows),
    }))
}

#[test]
fn a_window_that_is_in_front_is_made_key_and_not_activated_again() {
    let mut app = Fake {
        seen: FRONT,
        ..Default::default()
    };
    let done = bring_window(&mut app, APP);
    assert_eq!((done.path, done.landed()), ("already_front", true));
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
    let (text, facts, error) = told(Activation::MacWindow(done));
    assert!(text.contains("restored from the Dock") && !error, "{text}");
    assert_eq!(facts["path"], "skylight_process_exact_cocoa_ax");
    assert_eq!(
        (&facts["minimized"], &facts["unminimized"]),
        (&json!(false), &json!(true))
    );
}

#[test]
fn an_app_that_ignores_a_restore_is_asked_once_more_and_only_when_stuck() {
    let restore = |app: &mut Fake| restore(app, 7, NO_WAIT, NO_WAIT);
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
    let answer = |seen, minimized, accepted| {
        told(Activation::MacWindow(WindowActivation {
            target: APP,
            path: "ax",
            accepted,
            seen,
            minimized,
            timed_out: false,
        }))
    };
    let (none, stuck) = (
        Minimized::default(),
        Minimized {
            now: Some(true),
            restored: false,
        },
    );
    let covered = FrontView {
        frontmost: Some(400),
        occluder: Some(WindowTarget::new(200, 400)),
        ..FRONT
    };
    // #5385: another app's window over it does not take the focus from it.
    let (text, facts, error) = answer(covered, none, true);
    assert!(text.contains("Window 400 of pid 200 lies over part of it") && !error);
    assert_eq!(facts["exact_window_effect"]["frontmost_ordinary"], false);
    assert_eq!(facts["exact_window_effect"]["unobstructed"], false);
    assert_eq!(
        facts["observed"]["occluding_window"],
        json!({"pid": 200, "window_id": 400})
    );

    let (text, facts, error) = answer(FRONT, stuck, true);
    assert!(text.contains("still minimized in the Dock") && error);
    assert_eq!(facts["code"], "bring_to_front_window_still_minimized");
    assert_eq!(
        facts["failing_predicates"],
        json!(["front_in_process_on_display", "not_minimized"])
    );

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
    let nothing = FrontView {
        first_of_process: Some(8),
        ..BEHIND
    };
    for (seen, accepted, status) in [
        (sibling, true, "partial"),
        (unowned, true, "partial"),
        (workspace_only, true, "partial"),
        (nothing, true, "partial"),
        (nothing, false, "failed"),
    ] {
        let (_, facts, error) = answer(seen, none, accepted);
        assert!(error);
        assert_eq!(facts["code"], "bring_to_front_exact_window_unverified");
        assert_eq!(facts["status"], status, "{seen:?}");
    }
}

#[test]
fn an_app_that_shows_nothing_gets_its_primary_window_out_of_the_dock() {
    for (windows, primary) in [
        (vec![docked(1, false, true), docked(2, true, false)], 2),
        (vec![docked(1, false, false), docked(2, false, true)], 2),
        (vec![docked(1, false, false), docked(2, false, false)], 1),
    ] {
        let mut app = Fake {
            docked: vec![1, 2],
            dock: scanned(windows, Vec::new()),
            ..Default::default()
        };
        let (text, facts, error) = revealed(&mut app, NO_WAIT);
        assert_eq!(app.did, [format!("unminimize {primary}"), "raise".into()]);
        assert!(text.contains("restored its minimized window") && !error);
        assert_eq!(facts["unminimized_window_id"], primary);
        assert_eq!(facts["minimized_windows"], 1);
    }
    // One that shows a window keeps the others in the Dock.
    let mut app = Fake {
        docked: vec![1],
        dock: scanned(vec![docked(1, true, true)], Vec::new()),
        visible_at: Some(0),
        ..Default::default()
    };
    let (_, facts, _) = revealed(&mut app, NO_WAIT);
    assert_eq!(facts["minimized_windows"], Value::Null);
    assert!(app.did.is_empty());
}

#[test]
fn a_window_that_was_found_in_the_dock_and_not_restored_is_no_success() {
    let mut stuck = Fake {
        docked: vec![7],
        ignores: usize::MAX,
        dock: scanned(vec![docked(7, true, true)], Vec::new()),
        ..Default::default()
    };
    let (_, facts, error) = revealed(&mut stuck, NO_WAIT);
    assert_eq!(facts["code"], "bring_to_front_window_still_minimized");
    assert!(error);

    // One without an id cannot be asked, and counts although others did not
    // answer.
    let mut unaddressable = Fake {
        dock: DockScan {
            minimized: vec![DockedWindow {
                window: None,
                ..docked(0, true, true)
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    let (_, facts, error) = revealed(&mut unaddressable, NO_WAIT);
    assert_eq!(facts["code"], "bring_to_front_window_still_minimized");
    assert!(error && unaddressable.did.is_empty());
}

#[test]
fn an_app_without_windows_is_activated_at_once_and_says_so() {
    for (complete, minimized, says) in [
        (true, json!(0), "no visible or minimized window"),
        (false, Value::Null, "minimized ones could not be read"),
    ] {
        let mut app = Fake {
            dock: DockScan {
                complete,
                ..Default::default()
            },
            ..Default::default()
        };
        let started = Instant::now();
        let (text, facts, error) = revealed(&mut app, Duration::from_secs(30));
        assert!(started.elapsed() < Duration::from_secs(10), "it waited");
        assert!(text.contains(says) && !error, "{text}");
        assert_eq!(facts["activated"], true);
        assert_eq!(facts["minimized_windows"], minimized);
    }
}

#[test]
fn a_window_on_its_way_from_another_space_keeps_the_dock_alone() {
    let app = |in_dock: bool, visible_at| Fake {
        docked: vec![7],
        dock: scanned(
            in_dock.then(|| docked(7, true, true)).into_iter().collect(),
            vec![9],
        ),
        off_screen: vec![elsewhere(9)],
        visible_at,
        ..Default::default()
    };
    let wait = Duration::from_millis(30);
    for (mut app, code, failed) in [
        (app(true, Some(3)), "process_verified", false),
        // It never came: fine only while nothing is known to be minimized.
        (app(false, None), "process_verified", false),
        (app(true, None), "window_not_visible", true),
    ] {
        let (text, facts, error) = revealed(&mut app, wait);
        assert_eq!(facts["code"], format!("bring_to_front_{code}"), "{text}");
        assert_eq!(error, failed);
        assert!(app.did.is_empty(), "leave the Dock alone");
    }
}

#[test]
fn an_unlisted_window_on_another_space_is_asked_whether_it_is_minimized() {
    let off_screen = [
        elsewhere(1),
        elsewhere(2),
        elsewhere(3),
        elsewhere(4),
        OffScreenWindow {
            on_other_space: false,
            ..elsewhere(5)
        },
    ];
    let app = |complete| Fake {
        docked: vec![1, 3, 5],
        dock: DockScan {
            complete,
            ..scanned(vec![docked(1, true, true)], vec![2])
        },
        ..Default::default()
    };
    let long = Duration::from_secs(30);
    assert_eq!(
        scan(&mut app(true), &off_screen, long),
        scanned(
            vec![docked(1, true, true), docked(3, false, true)],
            vec![2, 4]
        )
    );
    // Neither an app that did not answer nor a spent budget is asked.
    for (mut app, budget) in [(app(false), long), (app(true), NO_WAIT)] {
        let scan = scan(&mut app, &off_screen, budget);
        assert_eq!((scan.open, scan.complete), (vec![2, 3, 4], false));
    }
}

#[test]
fn an_app_that_never_became_frontmost_reports_no_windows() {
    for (accepted, status) in [(true, "partial"), (false, "failed")] {
        let (_, facts, error) = told(Activation::MacApp(AppActivation {
            accepted,
            frontmost: false,
            windows: None,
        }));
        assert!(error);
        assert_eq!(facts["code"], "bring_to_front_process_unverified");
        assert_eq!(facts["status"], status);
        assert_eq!(facts["visible_windows"], Value::Null);
    }
}

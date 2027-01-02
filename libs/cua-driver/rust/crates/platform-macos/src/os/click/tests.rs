// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::{element::*, hit_test::*, link::*, *};
use crate::{
    ax::{bindings, exact_target::AxWindowId, web_effect::PageChange},
    element_effect::toggle_press_shows,
    events::AxWait,
    os::gate,
    window_change_detector::{Changes, WindowEvent},
};
use cua_driver_core::{
    action_record::{ActionEffect, ActualDelivery, EscalationKind, EvidenceKind},
    os::RefusalCode,
};
use std::{cell::Cell, time::Duration};

const TICK: Duration = Duration::from_millis(1);
const LONG: Duration = Duration::from_secs(30);

/// A wait for an app that never sends a notice.
fn silent() -> AxWait<'static> {
    AxWait::arm(0, &[])
}

fn sent() -> DeliveryOutcome {
    DeliveryOutcome::sent(ActionTransport::MacosAxAction, ActualDelivery::Background)
}

fn confirmed() -> DeliveryOutcome {
    sent().verified(EvidenceKind::AccessibilityReadback, "the value moved")
}

fn escalation(sent: &DeliveryOutcome) -> Option<EscalationKind> {
    sent.record.escalation.as_ref().map(|to| to.kind)
}

/// A press on a web textarea leaves focus where it was; the driver has to ask
/// for it, but not while WebKit is still handling the press.
#[test]
fn a_focus_request_waits_out_the_press_and_is_retried_a_few_times() {
    let ms = Duration::from_millis;
    for (elapsed, attempts, last, due) in [
        (39, 0, None, false),
        (40, 0, None, true),
        (80, 1, Some(40), false),
        (100, 1, Some(40), true),
        (300, 3, Some(240), true),
        (900, 4, Some(240), false),
    ] {
        assert_eq!(focus_request_due(ms(elapsed), attempts, last.map(ms)), due);
    }
}

#[test]
fn only_a_press_on_a_text_input_of_a_page_waits_for_dom_focus() {
    for role in ["AXTextArea", "AXTextField", "AXComboBox", "AXIncrementor"] {
        assert!(needs_web_focus_settle("AXPress", role, || true), "{role}");
    }
    assert!(!needs_web_focus_settle("AXPress", "AXTextField", || false));
    for (action, role) in [("AXShowMenu", "AXTextField"), ("AXPress", "AXButton")] {
        assert!(!needs_web_focus_settle(action, role, || panic!(
            "ancestors are not read for {action} on {role}"
        )));
    }
}

#[test]
fn a_modified_selection_needs_a_transition_that_keeps_the_others() {
    assert!(selection_readback_confirms(true, true, false, true));
    assert!(!selection_readback_confirms(false, false, false, true));
    assert!(selection_readback_confirms(true, false, true, true));
    assert!(!selection_readback_confirms(true, true, true, true));
    assert!(!selection_readback_confirms(false, true, true, false));
}

#[test]
fn element_multi_clicks_preserve_the_gesture_unless_ax_open_is_advertised() {
    let open = ["AXOpen".to_owned()];
    assert!(!needs_pointer("left", 2, &open));
    assert!(needs_pointer("left", 2, &[]));
    assert!(needs_pointer("left", 3, &open));
    assert!(needs_pointer("middle", 1, &open));
    assert!(!needs_pointer("right", 1, &open));
}

/// Background pixel typing into Electron depends on the focus action.
#[test]
fn pixel_click_accepts_the_internal_focus_action() {
    let element = Some(&[][..]);
    assert!(validate_click_action("focus", None).is_ok());
    assert!(validate_click_action("show_alternate_ui", element).is_ok());
    assert!(validate_click_action("focus", element).is_err());
    assert!(validate_click_action("hover", None).is_err());
    let paste = ["Name:Paste\nTarget:0x0\nSelector:(null)".to_owned()];
    assert!(validate_click_action("Paste", Some(&paste[..])).is_ok());
}

/// A suspected no-op names the rung that reaches the control. A window the press opened lifts it;
/// one the previous action opened late does not.
#[test]
fn a_suspected_noop_escalates_unless_the_press_opened_a_window() {
    let window = |window_id| {
        vec![WindowEvent {
            window_id,
            pid: 1,
            app_name: "App".into(),
            title: String::new(),
        }]
    };
    let quiet = Changes::no_change();
    let earlier = Changes {
        earlier_new_windows: window(7),
        ..Changes::no_change()
    };
    let opened = Changes {
        new_windows: window(8),
        ..Changes::no_change()
    };
    for (suspicion, rung) in [
        (
            NoopSuspicion::UnadvertisedAction,
            EscalationKind::RetryWithPixelTarget,
        ),
        (
            NoopSuspicion::BackgroundWebUnchanged,
            EscalationKind::RetryWithForegroundDelivery,
        ),
    ] {
        for changes in [&quiet, &earlier] {
            let sent = changes.after(suspected(sent(), Some(suspicion)));
            assert_eq!(sent.record.effect, ActionEffect::SuspectedNoop);
            assert_eq!(escalation(&sent), Some(rung));
        }
        let sent = opened.after(suspected(sent(), Some(suspicion)));
        assert_eq!(sent.record.effect, ActionEffect::Unverifiable);
        assert_eq!((escalation(&sent), sent.notes.len()), (None, 1));

        let sent = quiet.after(suspected(confirmed(), Some(suspicion)));
        assert_eq!(sent.record.effect, ActionEffect::Confirmed);
        assert_eq!(escalation(&sent), None);
    }
    let clicked = |unadvertised, sent| Clicked {
        unadvertised,
        ..Clicked::from(sent)
    };
    assert_eq!(clicked(false, sent()).noop_suspicion(), None);
    assert_eq!(clicked(true, confirmed()).noop_suspicion(), None);
    let unadvertised = Some(NoopSuspicion::UnadvertisedAction);
    assert_eq!(clicked(true, sent()).noop_suspicion(), unadvertised);
}

#[test]
fn only_the_control_can_confirm_a_web_press() {
    for (page, effect) in [
        (PageChange::Changed, ActionEffect::Unverifiable),
        (PageChange::Unknown, ActionEffect::Unverifiable),
        (PageChange::Unchanged, ActionEffect::SuspectedNoop),
    ] {
        let mut click = Clicked {
            page,
            ..Clicked::from(sent())
        };
        let suspicion = click.noop_suspicion();
        assert_eq!(suspected(sent(), suspicion).record.effect, effect);
        click.sent = press::Change::Control.confirm(click.sent);
        assert_eq!(click.noop_suspicion(), None);
        let record = click.sent.record;
        assert_eq!(record.evidence[0].kind, EvidenceKind::AccessibilityReadback);
        let result = record.public_result().unwrap();
        assert_eq!(result.effect, ActionEffect::Confirmed);
        assert!(result.escalation.is_none());
        let evidence = result.evidence.unwrap();
        assert_eq!(evidence.len(), 1);
        assert_eq!(
            evidence[0].kind,
            cua_driver_contract::ActionEvidenceKind::ValueReadback
        );
    }
}

/// #6082: only a press or show-menu on a control that owns its menu waits.
#[test]
fn only_menu_owning_controls_wait_for_their_menu() {
    for role in ["AXMenuButton", "AXPopUpButton"] {
        assert!(opens_menu("AXPress", role) && opens_menu("AXShowMenu", role));
        assert!(!opens_menu("AXConfirm", role), "{role}");
    }
    assert!(!opens_menu("AXPress", "AXMenuBarItem"));
    assert!(!opens_menu("AXShowMenu", "AXButton"));
}

/// #3835: Finder's toolbar view switcher applies an AXPress and returns
/// -25205. Only a radio button or checkbox shows such a press in its value.
#[test]
fn an_erroring_toggle_press_counts_only_when_its_value_settles() {
    let press = ["AXPress".to_owned()];
    assert!(is_toggle_press("AXPress", "AXRadioButton", &press));
    assert!(!is_toggle_press("AXPress", "AXButton", &press));
    assert!(!is_toggle_press("AXPress", "AXRadioButton", &[]));

    assert!(toggle_press_shows("AXCheckBox", "2", "1"), "mixed state");
    assert!(!toggle_press_shows("AXCheckBox", "1", "1"));
    let another = "a radio turning off was another radio's press";
    assert!(!toggle_press_shows("AXRadioButton", "1", "0"), "{another}");

    let settled = |reads: &[Option<&str>]| {
        let mut reads = reads.iter().map(|read| read.map(str::to_owned));
        let shows = |now: &str| toggle_press_shows("AXRadioButton", "0", now);
        let zero = Duration::ZERO;
        settled_value(&silent(), shows, || reads.next().flatten(), zero, zero)
    };
    assert_eq!(settled(&[Some("1"), Some("1")]).as_deref(), Some("1"));
    for unsettled in [&[Some("1"), Some("0")][..], &[Some("1"), None], &[None]] {
        assert_eq!(settled(unsettled), None, "{unsettled:?}");
    }
}

#[test]
fn a_refusal_after_a_failed_press_says_that_it_may_have_acted() {
    let refused = || Refusal::background("drawn by a helper");
    let untouched = after_press(refused(), None);
    assert_eq!(untouched.fault().unwrap().effect, Effect::Refused);
    let failed = FailedPress {
        prior_front: None,
        error: "no answer".into(),
    };
    let tried = after_press(refused(), Some(&failed));
    let fault = tried.fault().unwrap();
    assert_eq!(fault.effect, Effect::Uncertain);
    assert!(fault.caution.as_deref().unwrap().contains("no answer"));
}

/// #7086: only an advertised press or a focus is taken. #5484: an AXPress drops a page's
/// coordinates.
#[test]
fn hit_test_acts_only_on_an_advertised_native_press_or_a_focus() {
    let native = || false;
    assert!(hit_test_acts_on(false, native, || vec!["AXPress".into()]));
    assert!(!hit_test_acts_on(false, native, || vec![
        "AXShowMenu".into()
    ]));
    let unread = || panic!("a web element's actions are not read");
    assert!(!hit_test_acts_on(false, || true, unread));
    assert!(hit_test_acts_on(true, || panic!("not read"), Vec::new));
}

/// Errors that mean the request never reached the app keep failing.
#[test]
fn only_errors_an_app_returns_after_acting_qualify() {
    for (error, acted, sheet) in [
        (-25200, true, true),
        (-25205, true, true),
        (-25206, true, true),
        (-25204, false, true),
        (-25201, false, false),
        (-25202, false, false),
        (-25211, false, false),
    ] {
        assert_eq!(press_error_may_have_acted(error), acted, "{error}");
        assert_eq!(press_error_may_have_opened_sheet(error), sheet, "{error}");
    }
}

#[test]
fn a_press_counts_by_the_window_it_closed_or_the_sheet_it_opened() {
    // Already gone before the press: not its doing, and not even polled.
    let polled = || panic!("must not be polled");
    assert_eq!(
        press_window_outcome(&[], |_| polled(), polled, TICK, TICK),
        None
    );
    let unchanged = press_window_outcome(&[7], |_| true, || false, TICK, TICK);
    assert_eq!(unchanged, None);

    let reads = Cell::new(0);
    let third = || {
        reads.set(reads.get() + 1);
        reads.get() >= 3
    };
    let late = press_window_outcome(&[7], |_| !third(), || false, LONG, TICK);
    assert_eq!(late.as_deref(), Some("window 7 closed"));
    reads.set(0);
    let late = press_window_outcome(&[7], |_| true, third, LONG, TICK);
    assert_eq!(late.as_deref(), Some("a modal sheet opened over it"));

    // #10318: pressing an alert button through a snapshot of the window the
    // alert is attached to closes the alert, not that window.
    let (parent, alert) = (596, 597);
    let open = |id: &u32| *id == parent;
    let closed = press_window_outcome(&[alert, parent], open, || false, TICK, TICK);
    assert_eq!(closed.as_deref(), Some("window 597 closed"));
}

/// Finder's AXOpen on a folder: -25205, the icon is destroyed and the window
/// title moves to the folder. Anything less keeps the error.
#[test]
fn an_erroring_open_counts_only_when_its_element_is_gone_and_the_window_changed() {
    let run = |error, gone, after: &str| {
        let gone = || gone;
        let title = || Some(after.to_owned());
        let limit = Duration::from_millis(30);
        replaced_element_title(&silent(), error, "findme", gone, title, limit)
    };
    let unsupported = bindings::kAXErrorAttributeUnsupported;
    assert_eq!(run(unsupported, true, "old").as_deref(), Some("old"));
    assert_eq!(run(unsupported, false, "old"), None);
    assert_eq!(run(unsupported, true, "findme"), None);
    assert_eq!(run(bindings::kAXErrorInvalidUIElement, true, "old"), None);
}

#[test]
fn background_press_needs_the_key_window_only_in_a_native_background_app() {
    assert!(press_needs_key_window("AXPress", Some(1), 2, || true));
    assert!(!press_needs_key_window("AXPress", Some(2), 2, || true));
    assert!(!press_needs_key_window("AXPress", Some(1), 2, || false));
    assert!(!press_needs_key_window("AXShowMenu", Some(1), 2, || true));
}

#[test]
fn a_gate_covers_the_pointer_only_when_read_at_once_unchanged_and_visible() {
    use cua_driver_core::background_input::{
        BackgroundTargetFacts, ElementAncestry, WindowServerOwnership,
    };
    let covers = |retried, app_hidden, epoch| {
        let gate = gate::Admitted {
            under_lock: false,
            retried,
            window: None,
            focused_window: None,
            ax_target_exact: false,
            epoch: 12,
            windows_epoch: 4,
            facts: BackgroundTargetFacts {
                window_server: WindowServerOwnership::SamePid,
                ax_window_present: true,
                target_minimized: Some(false),
                app_hidden: Some(app_hidden),
                competing_keyboard_destinations: 0,
                element: ElementAncestry::ProvenDescendant,
                screen_locked: false,
                locked_on_screen_siblings: None,
                app_unresponsive: false,
            },
        };
        gate_covers_pointer(&gate, 42, 10, epoch)
    };
    assert!(covers(false, false, 12));
    assert!(!covers(false, false, 13));
    assert!(!covers(true, false, 12));
    assert!(!covers(false, true, 12));
}

#[test]
fn a_hit_test_press_says_what_it_acted_on() {
    let press = hit_test_press(false, None);
    assert_eq!(press.action.as_deref(), Some("AXPress"));
    assert_eq!(press.record.effect, ActionEffect::Unverifiable);
    let witnessed = press::Change::Sibling.confirm(press);
    assert_eq!(witnessed.record.effect, ActionEffect::Confirmed);
    assert_eq!(
        witnessed.record.evidence[0].kind,
        EvidenceKind::AccessibilityReadback
    );
    assert_eq!(
        hit_test_press(true, None).action.as_deref(),
        Some("AXFocused")
    );

    let popup = Clicked {
        page: PageChange::Unchanged,
        ..Clicked::from(hit_test_press(false, Some("AXMenuItem")))
    }
    .finish();
    assert!(popup
        .record
        .detail
        .as_deref()
        .unwrap()
        .contains("AXMenuItem"));
    assert_eq!(popup.record.effect, ActionEffect::SuspectedNoop);
    assert_eq!(
        escalation(&popup),
        Some(EscalationKind::RetryWithForegroundDelivery)
    );
}

#[test]
fn a_target_that_stole_the_front_is_not_the_app_to_go_back_to() {
    assert_eq!(effective_prior_front(Some(10), Some(42), 42), Some(10));
    assert_eq!(effective_prior_front(Some(10), Some(99), 42), Some(99));
    assert_eq!(effective_prior_front(None, Some(42), 42), Some(42));
    assert_eq!(effective_prior_front(Some(10), None, 42), None);

    let known = |attempted, front| {
        let front = Some(front);
        pixel_suppress_known_front(attempted, Some(10), front, Some(front))
    };
    assert_eq!(known(false, 10), Some(Some(10)));
    // A failed AX press or a target that took the front forces a live read.
    assert_eq!(known(true, 10), None);
    assert_eq!(known(false, 42), None);
}

#[test]
fn link_click_routes_to_pixel_only_for_confirmed_press_without_axpress() {
    let routes = |action: &str, button, role, advertised: &[&str], confirmed| {
        let advertised: Vec<_> = advertised.iter().map(|&name| name.to_owned()).collect();
        should_route_link_click_to_pixel(action, button, role, &advertised, confirmed)
    };
    for action in ["press", "click", "AXPress"] {
        assert!(routes(action, "left", "AXLink", &[], true));
        assert!(routes(action, "left", "AXLink", &["AXShowMenu"], true));
        assert!(!routes(action, "left", "AXLink", &["AXPress"], true));
        assert!(!routes(action, "left", "AXLink", &[], false), "unread");
        // A right-button press alias means the menu.
        let menu = resolve_element_click_action("right", action.to_owned());
        assert_eq!(menu, "show_menu");
    }
    assert!(!routes("press", "right", "AXLink", &[], true));
    assert!(!routes("show_menu", "left", "AXLink", &[], true));
    assert!(!routes("press", "left", "AXButton", &[], true));
    assert_eq!(resolve_element_click_action("right", "open".into()), "open");
}

/// A token read from a parent window can name a control in its sheet.
#[test]
fn a_pixel_click_goes_to_the_sheet_that_holds_the_element() {
    let target = |asked, window| pixel_target_window_id(asked, window);
    assert_eq!(target(10, None), 10);
    assert_eq!(target(10, Some(AxWindowId::sheet(20, 10))), 20);
    assert_eq!(target(20, Some(AxWindowId::sheet(20, 10))), 20);
    assert_eq!(target(10, Some(AxWindowId::nested_sheet(30, 20, 10))), 30);
    assert_eq!(target(10, Some(AxWindowId::window(99))), 10);
    assert_eq!(target(10, Some(AxWindowId::sheet(0, 10))), 10);
}

#[test]
fn a_rectangle_holds_its_origin_but_not_its_far_edges() {
    let window = [200.0, 120.0, 440.0, 172.0];
    assert!(holds(window, (200.0, 120.0)));
    // Negative origin on a secondary display.
    assert!(holds([-1000.0, -200.0, 400.0, 300.0], (-900.0, -50.0)));
    for outside in [(199.9, 200.0), (640.0, 200.0), (350.0, 292.0)] {
        assert!(!holds(window, outside), "{outside:?}");
    }
    assert!(!holds(window, (f64::NAN, 200.0)));
    assert!(!holds([200.0, 120.0, 0.0, 172.0], (200.0, 200.0)));
}

/// A link scrolled out of its viewport can still lie inside the window, where
/// a click would hit what covers it.
#[test]
fn a_link_is_clicked_only_where_its_viewport_shows_it() {
    const CLIP: [f64; 4] = [100.0, 160.0, 400.0, 280.0];
    let bounds = || crate::windows::WindowBounds {
        x: 100.0,
        y: 100.0,
        width: 400.0,
        height: 400.0,
    };
    // Ancestors from the nearest up, each with its role and frame.
    let resolve = |ancestors: &[(&str, Option<[f64; 4]>)], center| {
        resolve_link_point_with("[1] AXLink", 7, Some(center), Some(bounds()), |point| {
            find_clipping_viewport(
                ancestors.iter(),
                point,
                |node| Some(node.0.to_owned()),
                |node| node.1,
            )
        })
    };
    let scroll = [("AXGroup", Some([0.0; 4])), ("AXScrollArea", Some(CLIP))];
    let inside = (250.0, 250.0);
    assert_eq!(
        resolve(&scroll, inside).unwrap(),
        Aim::in_window(7, inside, (150.0, 150.0))
    );
    for hidden in [(250.0, 159.9), (250.0, 440.0), (50.0, 250.0)] {
        let refused = resolve(&scroll, hidden).unwrap_err();
        assert!(refused.is(RefusalCode::ElementNotVisible), "{refused}");
    }
    // The outer of two viewports clips too, and a sheet ends the walk.
    let wider = [("AXWebArea", Some([0.0, 0.0, 900.0, 900.0])), scroll[1]];
    assert!(resolve(&wider, (250.0, 140.0)).is_err());
    assert!(resolve(&[("AXSheet", None), scroll[1]], (250.0, 130.0)).is_ok());
    assert!(resolve(&[("AXScrollArea", None)], (250.0, 130.0)).is_ok());

    let point = |center, bounds| {
        resolve_link_point_with("[1] AXLink", 7, center, bounds, |_| None).unwrap_err()
    };
    assert!(point(None, Some(bounds())).is(RefusalCode::ElementNotVisible));
    assert!(point(Some(inside), None).is(RefusalCode::WindowNotFound));
}

#[test]
fn click_defers_window_cache_invalidation_only_for_background_window_pixels() {
    for desktop in [false, true] {
        for has_element in [false, true] {
            for foreground in [false, true] {
                assert_eq!(
                    super::click_defers_window_cache_invalidation(desktop, has_element, foreground),
                    !desktop && !has_element && !foreground,
                    "desktop={desktop} has_element={has_element} foreground={foreground}"
                );
            }
        }
    }
}

#[tokio::test]
async fn foreground_pixel_click_admitted_while_prewarm_blocked_past_patience() {
    use crate::{
        capture::{not_a_panel, KnownSize},
        event_cache::Bounded,
        windows::{fixture, TestPanelServiceGate},
    };
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    };

    const PID: i32 = 42;
    const WID: u32 = 77;
    const SERVICE_PID: i32 = 900;
    let desc = fixture(WID, PID, 0, [100.0, 200.0, 600.0, 400.0]);

    let run_click = |panel_gate: Arc<TestPanelServiceGate>,
                     desc: crate::windows::WindowDescription,
                     allow_fg_fetch: bool| async move {
        let fg_fetches = Arc::new(AtomicUsize::new(0));
        let fg_fetches_resolve = Arc::clone(&fg_fetches);
        let mut snapshot = ActionWindowSnapshot::default();
        let mut steps = Steps::start("click", (PID as u32, Some(u64::from(WID))), true);
        let resolve = async move {
            let desc_clone = desc.clone();
            let resolved = spawn_blocking(move || {
                px_frame::resolve_with(
                    Some(PID),
                    WID,
                    || Bounded::Ready(Some(desc_clone)),
                    |window| {
                        let fg_fetches_call = Arc::clone(&fg_fetches_resolve);
                        match panel_gate.is_open_save_panel(window, SERVICE_PID, None, move |_| {
                            if allow_fg_fetch {
                                fg_fetches_call.fetch_add(1, Ordering::SeqCst);
                                Some(Vec::new())
                            } else {
                                panic!(
                                    "same-fence caller within patience must coalesce onto prewarm"
                                )
                            }
                        }) {
                            Bounded::Ready(is_panel) => match not_a_panel(is_panel) {
                                Ok(()) => Bounded::Ready(Ok(KnownSize {
                                    pixels: (1200, 800),
                                    scale: 2.0,
                                    source: "computed",
                                })),
                                Err(unknown) => Bounded::Ready(Err(unknown)),
                            },
                            Bounded::TimedOut => Bounded::TimedOut,
                        }
                    },
                    |_| panic!("must not capture when panel check admits the window"),
                )
            })
            .await
            .expect("worker thread must not panic");
            match resolved {
                Bounded::Ready(res) => res,
                Bounded::TimedOut => Err(gate::windowserver_timeout_refusal(PID, WID)),
            }
        };
        let started = Instant::now();
        let aim = admit_foreground_window_pixel_with(
            WID,
            resolve,
            |frame| Ok(frame.to_screen(60.0, 80.0)),
            &mut snapshot,
            &mut steps,
        )
        .await
        .expect("foreground pixel click must not fail fast behind a blocked prewarm");
        assert_eq!(aim, Aim::in_window(WID, (130.0, 240.0), (30.0, 40.0)));
        assert!(snapshot.cached_window_description(WID).is_some());
        assert_eq!(steps.stop_reason(), None);
        assert!(
            started.elapsed() < gate::HARD_DEADLINE,
            "click took {:?}, expected < HARD_DEADLINE ({:?})",
            started.elapsed(),
            gate::HARD_DEADLINE
        );
        fg_fetches.load(Ordering::SeqCst)
    };

    let start_blocked_prewarm = |release: Option<mpsc::Receiver<()>>, hold: Duration| {
        let panel_gate = Arc::new(TestPanelServiceGate::new());
        let (entered_tx, entered_rx) = mpsc::channel();
        let finished = Arc::new(AtomicBool::new(false));
        let finished_bg = Arc::clone(&finished);
        assert!(panel_gate.try_start_prewarm(SERVICE_PID, move |_| {
            let _ = entered_tx.send(());
            if let Some(release_rx) = release {
                let _ = release_rx.recv_timeout(hold);
            } else {
                std::thread::sleep(hold);
            }
            finished_bg.store(true, Ordering::Release);
            Some(Vec::new())
        }));
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("prewarm must enter");
        (panel_gate, finished)
    };

    // 1. Same-fence click arriving within the 1 s prewarm coalescing window
    //    waits past 1 s through the 1.5 s prewarm and succeeds within HARD_DEADLINE.
    let (joined_gate, _) = start_blocked_prewarm(None, Duration::from_millis(1_500));
    // 2. Same-fence click arriving after 1.1 s (past the 1 s patience while the
    //    prewarm is still blocked) spawns its own foreground probe and finishes
    //    before the blocked prewarm is released.
    let (past_patience_release_tx, past_patience_release_rx) = mpsc::channel();
    let (past_patience_gate, past_patience_finished) =
        start_blocked_prewarm(Some(past_patience_release_rx), Duration::from_secs(5));
    // 3. Newer-fence click (after cache invalidation) starts its own foreground
    //    probe immediately while the 1.5 s prewarm is still blocked.
    let (newer_fence_gate, _) = start_blocked_prewarm(None, Duration::from_millis(1_500));
    newer_fence_gate.invalidate();

    let past_patience_task = async {
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        let t0 = Instant::now();
        let fetches = run_click(Arc::clone(&past_patience_gate), desc.clone(), true).await;
        assert_eq!(
            fetches, 1,
            "past-patience click must run its own foreground probe instead of joining the stalled prewarm"
        );
        assert!(
            !past_patience_finished.load(Ordering::Acquire),
            "past-patience click must complete before the blocked prewarm unblocks"
        );
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "past-patience click took {:?}, expected prompt foreground completion while prewarm stayed blocked",
            t0.elapsed()
        );
        let _ = past_patience_release_tx.send(());
    };
    let newer_fence_task = async {
        let t0 = Instant::now();
        let fetches = run_click(Arc::clone(&newer_fence_gate), desc.clone(), true).await;
        assert_eq!(
            fetches, 1,
            "newer-fence click must run its own foreground probe"
        );
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "newer-fence click should not wait for the blocked 1.5 s prewarm"
        );
    };
    let (joined_fetches, (), ()) = tokio::join!(
        run_click(Arc::clone(&joined_gate), desc.clone(), false),
        past_patience_task,
        newer_fence_task,
    );
    assert_eq!(joined_fetches, 0);

    // Sub-second panel timeout refusal records `hard_timeout_panel` on Steps.
    let mut snapshot = ActionWindowSnapshot::default();
    let mut steps = Steps::start("click", (PID as u32, Some(u64::from(WID))), true);
    let refused = admit_foreground_window_pixel_with(
        WID,
        async {
            Err(gate::px_frame_timeout_refusal(
                PID,
                WID,
                gate::Stalled::PanelService,
            ))
        },
        |frame| Ok(frame.to_screen(10.0, 10.0)),
        &mut snapshot,
        &mut steps,
    )
    .await
    .expect_err("must propagate panel timeout refusal");
    assert_eq!(gate::refusal_stop(&refused), "hard_timeout_panel");
    assert_eq!(steps.stop_reason(), Some("hard_timeout_panel"));

    for panel_gate in [joined_gate, past_patience_gate, newer_fence_gate] {
        let limit = Instant::now() + Duration::from_secs(3);
        while panel_gate.has_active_flight() {
            assert!(Instant::now() < limit, "prewarm thread did not exit");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

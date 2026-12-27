// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use crate::ax::exact_target::AxWindowId;
use crate::tools::backend::Native;
use crate::windows::{WindowBounds, WindowDescription, WindowOwner};
use cua_driver_core::background_input::{
    BackgroundTargetFacts, ElementAncestry, WindowServerOwnership,
};

const TICK: Duration = Duration::from_millis(1);

fn names(actions: &[&str]) -> Vec<String> {
    actions.iter().map(|action| action.to_string()).collect()
}

// ── Which path a click takes ─────────────────────────────────────────────────

#[test]
fn element_multi_clicks_preserve_the_gesture_unless_ax_open_is_advertised() {
    let open = ["AXOpen".to_owned()];
    assert_eq!(element_pointer_gesture("left", 2, &open), None);
    assert_eq!(
        element_pointer_gesture("left", 2, &[]),
        Some("double-click")
    );
    assert_eq!(
        element_pointer_gesture("left", 3, &open),
        Some("triple-click")
    );
    assert_eq!(
        element_pointer_gesture("middle", 1, &open),
        Some("middle-click")
    );
    assert_eq!(element_pointer_gesture("right", 1, &open), None);
}

/// The pixel focus rung keeps working after unknown AX action names
/// started refusing: background pixel typing into Electron depended on it.
#[test]
fn pixel_click_accepts_the_internal_focus_action() {
    let pixel = None;
    let element = Some(&[][..]);
    assert!(validate_click_action("focus", pixel).is_ok());
    assert!(validate_click_action("press", pixel).is_ok());
    assert!(validate_click_action("show_alternate_ui", element).is_ok());
    assert!(validate_click_action("focus", element).is_err());
    assert!(validate_click_action("hover", element).is_err());
    assert!(validate_click_action("hover", pixel).is_err());
    let paste = ["Name:Paste\nTarget:0x0\nSelector:(null)".to_owned()];
    assert!(validate_click_action("Paste", Some(&paste[..])).is_ok());
}

/// #3835: Finder's toolbar view switcher applies an AXPress and returns
/// -25205. Only a radio button or checkbox qualifies for the read-back.
#[test]
fn toggle_press_is_an_advertised_press_on_a_radio_or_checkbox() {
    let press = vec!["AXPress".to_owned()];
    assert!(is_toggle_press("AXPress", "AXRadioButton", &press));
    assert!(is_toggle_press("AXPress", "AXCheckBox", &press));
    assert!(
        !is_toggle_press("AXPress", "AXButton", &press),
        "a button has no value that shows the press"
    );
    assert!(!is_toggle_press("AXPick", "AXRadioButton", &press));
    assert!(
        !is_toggle_press("AXPress", "AXRadioButton", &[]),
        "AXPress not advertised"
    );
}

/// #7086: a background pixel click on an element that does not advertise
/// AXPress (an Excel toolbar group, a Finder list cell) reported "pressed
/// the background element via AX" while nothing changed. Whatever the
/// toolkit, only an advertised press or a focus is taken by the hit-test.
#[test]
fn hit_test_acts_only_on_an_advertised_press_or_a_focus() {
    let press = || vec!["AXPress".to_owned()];
    let no_press = || vec!["AXShowMenu".to_owned()];
    let native = || false;
    assert!(hit_test_acts_on(false, native, press));
    assert!(hit_test_acts_on(true, native, no_press));
    assert!(
        !hit_test_acts_on(false, native, no_press),
        "a press the element does not advertise"
    );
    assert!(!hit_test_acts_on(false, native, Vec::new));
}

/// #5484: an AXPress on web content drops the click's coordinates, so a
/// canvas or a caret placement never sees it. The hit-test leaves web
/// content to the routed pixel click without reading its actions; a
/// focus is still taken.
#[test]
fn hit_test_leaves_web_content_to_the_pixel_click() {
    assert!(!hit_test_acts_on(
        false,
        || true,
        || panic!("a web element's actions are not read")
    ));
    assert!(hit_test_acts_on(
        true,
        || panic!("a focus reads nothing"),
        Vec::new
    ));
}

/// A link without AXPress is clicked at its centre, but only when its actions
/// were really read and the caller asked for a plain left press.
#[test]
fn only_a_left_press_on_a_link_without_axpress_becomes_a_pixel_click() {
    let routed = |action, button, role, actions: &[&str], read| {
        should_route_link_click_to_pixel(action, button, role, &names(actions), read)
    };
    for action in ["press", "click", "AXPress"] {
        assert!(routed(action, "left", "AXLink", &[], true));
        assert!(routed(action, "left", "AXLink", &["AXShowMenu"], true));
        assert!(!routed(
            action,
            "left",
            "AXLink",
            &["AXShowMenu", "AXPress"],
            true
        ));
        assert!(!routed(action, "left", "AXLink", &[], false), "not read");
        assert!(!routed(action, "right", "AXLink", &[], true));
        assert!(!routed(action, "left", "AXButton", &[], true));
        let right = resolve_element_click_action("right", action.into());
        assert_eq!(right, "show_menu");
        let left = resolve_element_click_action("left", action.into());
        assert_eq!(left, action);
    }
    assert!(!routed("press", "middle", "AXLink", &[], true));
    assert!(!routed("show_menu", "left", "AXLink", &[], true));
    assert_eq!(resolve_element_click_action("right", "open".into()), "open");
}

#[test]
fn only_a_plain_left_click_on_a_raw_point_is_hit_tested() {
    let command = names(&["cmd"]);
    assert!(should_run_px_hit_test(false, "left", 1, &[]));
    assert!(!should_run_px_hit_test(true, "left", 1, &[]));
    assert!(!should_run_px_hit_test(false, "right", 1, &[]));
    assert!(!should_run_px_hit_test(false, "left", 2, &[]));
    assert!(!should_run_px_hit_test(false, "left", 1, &command));
}

/// Only a background left click into a known window may make the target active
/// without raising it; no other background click may activate anything.
#[test]
fn a_background_click_never_raises_the_target() {
    use PixelActivationPolicy::{AllowTargetWithoutRaise, ForegroundAssist, SuppressTarget};
    use PixelClickRoute::{BackgroundJavaAwt, BackgroundPid, ForegroundHid};
    for (button, foreground, window, route, policy) in [
        ("left", false, true, BackgroundPid, AllowTargetWithoutRaise),
        ("left", false, false, BackgroundPid, SuppressTarget),
        ("right", false, true, BackgroundPid, SuppressTarget),
        ("middle", false, true, BackgroundPid, SuppressTarget),
        ("left", false, true, BackgroundJavaAwt, SuppressTarget),
        ("left", true, true, ForegroundHid, ForegroundAssist),
    ] {
        let chosen = pixel_activation_policy(button, foreground, window, route);
        assert_eq!(chosen, policy, "{button} {route:?}");
    }
}

#[test]
fn background_press_needs_the_key_window_only_in_a_native_background_app() {
    assert!(press_needs_key_window("AXPress", Some(1), 2, || true));
    assert!(
        !press_needs_key_window("AXPress", Some(2), 2, || true),
        "frontmost"
    );
    assert!(
        !press_needs_key_window("AXPress", Some(1), 2, || false),
        "browser or Electron"
    );
    assert!(!press_needs_key_window("AXShowMenu", Some(1), 2, || true));
}

#[test]
fn effective_prior_front_preserves_user_app_after_target_focus_steal() {
    assert_eq!(
        effective_prior_front(Some(10), Some(42), 42),
        Some(10),
        "do not overwrite prior frontmost with the target that stole focus"
    );
    assert_eq!(effective_prior_front(Some(10), Some(10), 42), Some(10));
    assert_eq!(
        effective_prior_front(Some(10), Some(99), 42),
        Some(99),
        "preserve a switch to a different app"
    );
    assert_eq!(effective_prior_front(Some(42), Some(42), 42), Some(42));
    assert_eq!(effective_prior_front(None, Some(42), 42), Some(42));
    assert_eq!(effective_prior_front(Some(10), None, 42), None);
}

#[test]
fn pixel_suppress_known_front_drops_cached_front_after_hit_test_fallthrough() {
    assert_eq!(
        pixel_suppress_known_front(false, Some(10), Some(10), Some(Some(10)), false),
        Some(Some(10))
    );
    assert_eq!(
        pixel_suppress_known_front(false, None, None, Some(None), false),
        Some(None)
    );
    // Failed AX hit-test fallthrough forces a live frontmost read even when
    // restore_to happens to equal current_front.
    assert_eq!(
        pixel_suppress_known_front(true, Some(10), Some(10), Some(Some(10)), false),
        None
    );
    // Distinct restore_to (target stole focus) forces a live frontmost read.
    assert_eq!(
        pixel_suppress_known_front(true, Some(10), Some(42), Some(Some(42)), false),
        None
    );
    assert_eq!(
        pixel_suppress_known_front(false, Some(10), Some(42), Some(Some(42)), false),
        None
    );
    // Focus-without-raise mutation also clears known_front.
    assert_eq!(
        pixel_suppress_known_front(false, Some(10), Some(10), Some(Some(10)), true),
        None
    );
}

// ── Where a click lands ──────────────────────────────────────────────────────

#[test]
fn pixel_target_window_prefers_covering_sheet_own_id() {
    assert_eq!(pixel_target_window_id(10, None), 10);
    assert_eq!(pixel_target_window_id(10, Some(AxWindowId::window(10))), 10);
    // Token read from parent window 10 targeting a link inside attached sheet 20.
    assert_eq!(
        pixel_target_window_id(10, Some(AxWindowId::sheet(20, 10))),
        20
    );
    // Token read directly from sheet 20 stays on sheet 20.
    assert_eq!(
        pixel_target_window_id(20, Some(AxWindowId::sheet(20, 10))),
        20
    );
    // Nested sheet 30 inside sheet 20 inside window 10.
    assert_eq!(
        pixel_target_window_id(10, Some(AxWindowId::nested_sheet(30, 20, 10))),
        30
    );
    assert_eq!(
        pixel_target_window_id(20, Some(AxWindowId::nested_sheet(30, 20, 10))),
        30
    );
    // Unrelated window or zero id never overrides requested window.
    assert_eq!(pixel_target_window_id(10, Some(AxWindowId::window(99))), 10);
    assert_eq!(
        pixel_target_window_id(10, Some(AxWindowId::sheet(0, 10))),
        10
    );
}

#[test]
fn a_rectangle_holds_its_origin_but_not_its_far_edges() {
    let window = [200.0, 120.0, 440.0, 172.0];
    assert!(holds(window, (350.0, 200.0)));
    assert!(holds(window, (200.0, 120.0)));
    // Negative origin on a secondary display.
    assert!(holds([-1000.0, -200.0, 400.0, 300.0], (-900.0, -50.0)));
    for outside in [
        (199.9, 200.0),
        (640.0, 200.0),
        (350.0, 119.9),
        (350.0, 292.0),
        (f64::NAN, 200.0),
        (350.0, f64::INFINITY),
    ] {
        assert!(!holds(window, outside), "{outside:?}");
    }
    assert!(!holds([f64::NAN, 120.0, 440.0, 172.0], (350.0, 200.0)));
    assert!(!holds([200.0, 120.0, 0.0, 172.0], (200.0, 200.0)));
}

/// A link scrolled behind a toolbar is inside the window but not visible: a
/// click there would hit the toolbar.
#[test]
fn a_link_is_clicked_only_where_every_scroll_area_shows_it() {
    type Area = (&'static str, Option<[f64; 4]>);
    const OUTER: Area = ("AXScrollArea", Some([100.0, 160.0, 400.0, 280.0]));
    const INNER: Area = ("AXScrollArea", Some([120.0, 200.0, 200.0, 180.0]));
    const PAGE: Area = ("AXWebArea", Some([100.0, 160.0, 400.0, 240.0]));
    const GROUP: Area = ("AXGroup", Some([100.0, 160.0, 10.0, 10.0]));
    const UNKNOWN: Area = ("AXScrollArea", None);
    const SHEET: Area = ("AXSheet", None);
    let bounds = WindowBounds {
        x: 100.0,
        y: 100.0,
        width: 400.0,
        height: 400.0,
    };
    let resolve = |ancestors: &[Area], center| {
        let label = "[1] AXLink \"Docs\"";
        resolve_link_point_with(label, 7, center, Some(bounds.clone()), |point| {
            find_clipping_viewport(
                ancestors.iter(),
                point,
                |area| Some(area.0.to_owned()),
                |area| area.1,
            )
        })
    };
    let refused = |ancestors: &[Area], center| resolve(ancestors, center).unwrap_err().to_string();

    let shown = Aim::in_window(7, (250.0, 250.0), (150.0, 150.0));
    assert_eq!(resolve(&[GROUP, OUTER], Some((250.0, 250.0))), Ok(shown));
    for y in [130.0, 159.9, 440.0, 460.0] {
        let text = refused(&[GROUP, OUTER], Some((250.0, y)));
        assert!(text.contains("outside enclosing AXScrollArea's 400×280 pt viewport"));
        assert!(text.contains("Scroll it into view"), "{text}");
    }
    assert!(resolve(&[INNER, OUTER], Some((200.0, 300.0))).is_ok());
    assert!(resolve(&[INNER, OUTER], Some((350.0, 300.0))).is_err());
    assert!(refused(&[PAGE], Some((250.0, 420.0))).contains("AXWebArea's"));
    assert!(resolve(&[UNKNOWN], Some((250.0, 130.0))).is_ok());
    let behind_sheet = resolve(&[SHEET, OUTER], Some((250.0, 130.0)));
    assert!(behind_sheet.is_ok(), "a sheet is not clipped by its window");
    for unknown in [None, Some((f64::NAN, 250.0))] {
        assert!(refused(&[OUTER], unknown).contains("no resolvable on-screen center"));
    }
    assert!(refused(&[], Some((50.0, 250.0))).contains("outside window 7's"));
    assert_eq!(
        resolve_link_point_with("[1] AXLink", 7, Some((250.0, 250.0)), None, |_| None),
        Err(LinkPointRefusal::WindowNotFound { window_id: 7 })
    );
}

/// A gate read before the desktop changed says nothing about now.
#[test]
fn a_gate_covers_the_pointer_only_while_the_desktop_is_unchanged() {
    let gate = |retried, app_hidden| super::super::BackgroundGateOutcome {
        under_lock: false,
        retried,
        window: None,
        focused_window: None,
        gate_epoch: 12,
        gate_windows_epoch: 4,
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
    assert!(gate_covers_pointer(&gate(false, false), 42, 10, 12));
    assert!(!gate_covers_pointer(&gate(false, false), 42, 10, 13));
    assert!(!gate_covers_pointer(&gate(true, false), 42, 10, 12));
    assert!(!gate_covers_pointer(&gate(false, true), 42, 10, 12));
}

// ── Refusals ─────────────────────────────────────────────────────────────────

fn owned_by(owner: WindowOwner) -> anyhow::Error {
    let error = crate::input::skylight::check_window_owner_from(42, 7, owner);
    error.unwrap_err().into()
}

#[test]
fn a_foreground_click_on_a_closed_window_dispatches_nothing() {
    let started = Instant::now();
    let closed = crate::input::skylight::with_foreground_hid_activation_prepared(
        std::process::id() as i32,
        0,
        || panic!("must not prepare a click on a closed window"),
        || panic!("must not click a closed window"),
    );
    assert!(started.elapsed() < Duration::from_millis(200), "no settle");
    assert!(click_refusal(42, 0, true, &closed.unwrap_err()).is_some());
}

#[test]
fn a_target_that_changed_is_refused_with_a_code() {
    let foreign = WindowOwner::ForeignPid {
        owner_pid: 99,
        owner_app_name: "Browser".into(),
    };
    for (error, code) in [
        (owned_by(WindowOwner::Unknown), "window_not_found"),
        (owned_by(foreign), "window_pid_mismatch"),
    ] {
        let by_pixel = pixel_click_error(42, 7, PixelClickRoute::ForegroundHid, "click", &error);
        let by_token = click_refusal(42, 7, true, &error).unwrap();
        for refusal in [by_pixel, by_token] {
            let fields = refusal.fields();
            assert_eq!(
                (&fields["code"], &fields["effect"]),
                (&json!(code), &json!("refused"))
            );
            assert_eq!(
                (&fields["pid"], &fields["window_id"]),
                (&json!(42), &json!(7))
            );
            assert_eq!(fields["dispatched"], false);
            if code == "window_pid_mismatch" {
                assert_eq!(fields["owner_pid"], 99);
            }
        }
    }
    for stale in [StaleTarget::SheetBlocked, StaleTarget::IdentityChanged] {
        let error = anyhow::Error::new(stale).context("wrapped");
        let refusal = click_refusal(42, 7, false, &error).unwrap();
        assert_eq!(refusal.fields()["refusal"]["code"], "stale_element_token");
    }
    let disabled = crate::input::ax_actions::ElementDisabled {
        action: "AXPress".into(),
    };
    let refusal = click_refusal(42, 7, true, &disabled.into()).unwrap();
    assert_eq!(refusal.code(), Some("element_disabled"));
    let hidden = LinkPointRefusal::NotVisible("click: [3] AXLink is not visible".into());
    let refusal = click_refusal(42, 7, true, &hidden.into()).unwrap();
    assert_eq!(refusal.to_string(), "click: [3] AXLink is not visible");

    let other = anyhow::anyhow!("window never focused");
    assert!(click_refusal(42, 7, true, &other).is_none());
    let route = PixelClickRoute::ForegroundHid;
    let refusal = pixel_click_error(42, 7, route, "click", &other);
    assert_eq!(refusal.code(), Some("foreground_unavailable"));
}

/// Both paths look for an app's own popup over the target.
#[test]
fn a_popup_over_the_target_is_a_refusal_that_names_it() {
    let popup = WindowDescription {
        window_id: 9,
        pid: 42,
        app_name: "App".into(),
        title: String::new(),
        bounds: WindowBounds {
            x: 0.0,
            y: 0.0,
            width: 400.0,
            height: 300.0,
        },
        layer: 101,
        is_on_screen: true,
        alpha: 1.0,
    };
    let refusal = crate::tools::own_popup_refusal(42, 2, 50.0, 50.0, &popup, Some(2));
    let fields = refusal.fields();
    assert_eq!(fields["code"], "target_occluded");
    assert_eq!(fields["effect"], "refused");
    assert_eq!(fields["covering_window"], 9);
}

fn input(window_id: u64, edit: impl FnOnce(&mut Input<Native, Click>)) -> Input<Native, Click> {
    let native = cua_driver_core::observations::NATIVE_WINDOW_PIXELS_ARG;
    let mut input = Input {
        call: cua_driver_core::call::Call::parse(&json!({ native: true })),
        action: Click {
            button: "left".into(),
            count: 1,
            modifiers: Vec::new(),
            action: "press".into(),
            debug_image_out: None,
            recorded: None,
        },
        desktop: false,
        pid: 42,
        window_id: Some(window_id),
        element: cua_driver_core::element_token::ResolvedElement::None,
        point: Some((10.0, 10.0)),
    };
    edit(&mut input);
    input
}

/// These end before anything reads or touches the desktop.
#[tokio::test]
async fn an_impossible_click_is_refused_before_the_target_is_looked_up() {
    let os = Native {
        state: std::sync::Arc::new(ToolState::new(false, true, None)),
    };
    let missing = os.deliver_click(input(0, |_| {})).await.unwrap_err();
    assert_eq!(missing.code(), Some("px_window_not_found"));
    let modified = input(7, |input| input.action.modifiers = names(&["cmd"]));
    let refusal = os.deliver_click(modified).await.unwrap_err();
    assert_eq!(refusal.code(), Some("background_unavailable"));
    assert_eq!(refusal.fields()["escalation"]["recommended"], "foreground");
    let unknown = input(7, |input| input.action.action = "hover".into());
    assert!(os.deliver_click(unknown).await.is_err());
    let debug = input(7, |input| {
        input.call.capture_id = Some("capture".into());
        input.action.debug_image_out = Some("/dev/null".into());
    });
    let refusal = os.deliver_click(debug).await.unwrap_err();
    assert_eq!(refusal.code(), Some("invalid_arguments"));
}

// ── What a press did ─────────────────────────────────────────────────────────

fn window(window_id: u32) -> crate::window_change_detector::WindowEvent {
    crate::window_change_detector::WindowEvent {
        window_id,
        pid: 1,
        app_name: "App".into(),
        title: String::new(),
    }
}

fn pressed(verified: bool, suspicion: Option<NoopSuspicion>, changes: &Changes) -> DeliveryOutcome {
    let transport = ActionTransport::MacosAxAction;
    let sent = DeliveryOutcome::sent(transport, ActualDelivery::Background, "sent");
    ax_click_outcome(sent, verified, suspicion, changes)
}

fn escalation(sent: &DeliveryOutcome) -> Option<EscalationKind> {
    sent.record.escalation.as_ref().map(|to| to.kind)
}

/// A suspected no-op names the rung that reaches the control: a pixel for
/// an unadvertised action, the foreground for a page that acts only while
/// focused (#4243). A window the press opened lifts the suspicion; one the
/// previous action opened late does not.
#[test]
fn a_suspected_noop_escalates_unless_the_press_opened_a_window() {
    let earlier = Changes {
        earlier_new_windows: vec![window(7)],
        ..Changes::no_change()
    };
    let opened = Changes {
        new_windows: vec![window(8)],
        ..Changes::no_change()
    };
    for (suspicion, rung, note) in [
        (
            NoopSuspicion::UnadvertisedAction,
            EscalationKind::RetryWithPixelTarget,
            "",
        ),
        (
            NoopSuspicion::BackgroundWebUnchanged,
            EscalationKind::RetryWithForegroundDelivery,
            BACKGROUND_WEB_NOOP_NOTE,
        ),
    ] {
        for quiet in [&Changes::no_change(), &earlier] {
            let sent = pressed(false, Some(suspicion), quiet);
            assert_eq!(sent.record.effect, ActionEffect::SuspectedNoop);
            assert_eq!(escalation(&sent), Some(rung));
            assert_eq!(sent.summary, format!("sent{note}{}", quiet.result_suffix()));
        }
        let sent = pressed(false, Some(suspicion), &opened);
        assert_eq!(sent.record.effect, ActionEffect::Unverifiable);
        assert_eq!(escalation(&sent), None);
        assert_eq!(sent.summary, format!("sent{}", opened.result_suffix()));

        let sent = pressed(true, Some(suspicion), &Changes::no_change());
        assert_eq!(sent.record.effect, ActionEffect::Confirmed);
        assert!(sent.record.validate().is_ok());
        assert_eq!(escalation(&sent), None);
    }
    let sent = pressed(false, None, &Changes::no_change());
    assert_eq!(sent.record.effect, ActionEffect::Unverifiable);
    assert_eq!(escalation(&sent), None);
}

/// A press the driver confirmed, or one it has no evidence against, never
/// reads as a no-op.
#[test]
fn noop_suspicion_needs_evidence() {
    let outcome = |unadvertised, verified| AxClickOutcome {
        unadvertised,
        verified,
        ..AxClickOutcome::default()
    };
    assert_eq!(outcome(false, false).noop_suspicion(), None);
    assert_eq!(
        outcome(true, false).noop_suspicion(),
        Some(NoopSuspicion::UnadvertisedAction)
    );
    assert_eq!(outcome(true, true).noop_suspicion(), None);
}

/// #6082: only a press or show-menu on a control that owns its menu waits.
#[test]
fn only_menu_owning_controls_wait_for_their_menu() {
    for role in ["AXMenuButton", "AXPopUpButton"] {
        assert!(opens_menu("AXPress", role), "{role}");
        assert!(opens_menu("AXShowMenu", role), "{role}");
        assert!(!opens_menu("AXConfirm", role), "{role}");
    }
    assert!(!opens_menu("AXPress", "AXMenuBarItem"));
    assert!(!opens_menu("AXPress", "AXButton"));
    assert!(!opens_menu("AXShowMenu", "AXButton"));
}

/// #3835: some apps apply a press and still return an error; other errors mean
/// that the request never reached the app.
#[test]
fn only_errors_an_app_returns_after_acting_are_looked_into() {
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
fn an_erroring_press_counts_when_it_closed_a_window_or_opened_a_sheet() {
    use ErroringPressWindowOutcome::{Closed, OpenedSheet};
    let long = Duration::from_secs(30);
    let never = || -> bool { panic!("nothing to look at") };
    let closed = press_window_outcome(&[7], |_| false, never, TICK, TICK);
    assert_eq!(closed, Some(Closed(7)), "closing outranks a sheet");
    let sheet = press_window_outcome(&[7], |_| true, || true, TICK, TICK);
    assert_eq!(sheet, Some(OpenedSheet));
    let gone_before = press_window_outcome(&[], |_| never(), never, TICK, TICK);
    assert_eq!(gone_before, None);
    let unchanged = press_window_outcome(&[7], |_| true, || false, TICK, TICK);
    assert_eq!(unchanged, None);

    let mut reads = 0;
    let mut third = || {
        reads += 1;
        reads % 3 == 0
    };
    let late = press_window_outcome(&[7], |_| !third(), || false, long, TICK);
    assert_eq!(late, Some(Closed(7)));
    let late = press_window_outcome(&[7], |_| true, &mut third, long, TICK);
    assert_eq!(late, Some(OpenedSheet));
    // #10318: an alert addressed through its parent closes itself.
    let alert = press_window_outcome(&[597, 596], |id| *id == 596, || false, TICK, TICK);
    assert_eq!(alert, Some(Closed(597)));
}

/// A checkbox press shows as any state change; a radio press only as the
/// radio becoming selected.
#[test]
fn toggle_press_shows_as_the_value_the_press_produces() {
    assert!(toggle_press_shows("AXCheckBox", "0", "1"));
    assert!(toggle_press_shows("AXCheckBox", "1", "0"));
    assert!(toggle_press_shows("AXCheckBox", "2", "1"), "mixed state");
    assert!(!toggle_press_shows("AXCheckBox", "1", "1"));
    assert!(toggle_press_shows("AXRadioButton", "0", "1"));
    assert!(
        !toggle_press_shows("AXRadioButton", "1", "0"),
        "a radio turning off was another radio's press"
    );
    assert!(!toggle_press_shows("AXRadioButton", "1", "1"));
}

/// A wait for an app that never sends a notice.
fn silent() -> AxWait<'static> {
    AxWait::arm(0, &[])
}

/// Finder's AXOpen on a folder: -25205, the icon is destroyed and the
/// window title moves to the folder. Anything less keeps the error.
#[test]
fn an_erroring_open_counts_only_when_its_element_is_gone_and_the_window_changed() {
    use crate::ax::bindings::{
        kAXErrorAttributeUnsupported, kAXErrorFailure, kAXErrorInvalidUIElement, kAXErrorSuccess,
    };
    let ms = Duration::from_millis;
    let run = |err, gone_after: usize, after: &str, timeout| {
        let mut reads = 0;
        replaced_element_title(
            &silent(),
            err,
            "findme",
            || {
                reads += 1;
                reads > gone_after
            },
            || Some(after.to_string()),
            timeout,
        )
    };
    assert_eq!(
        run(kAXErrorAttributeUnsupported, 3, "old", ms(5_000)),
        Some("old".to_string())
    );
    // The element is still there: a real failure.
    assert_eq!(
        run(kAXErrorAttributeUnsupported, usize::MAX, "old", ms(30)),
        None
    );
    // Gone, but the window did not change.
    assert_eq!(run(kAXErrorAttributeUnsupported, 0, "findme", ms(30)), None);
    // Other errors, including a stale handle's, are never reinterpreted.
    for err in [kAXErrorInvalidUIElement, kAXErrorFailure, kAXErrorSuccess] {
        assert_eq!(
            replaced_element_title(
                &silent(),
                err,
                "findme",
                || panic!("probed after {err}"),
                || panic!("probed after {err}"),
                ms(30),
            ),
            None
        );
    }
}

/// An erroring toggle press counts only when the value shows the press
/// and a second read agrees on it.
#[test]
fn erroring_toggle_press_counts_only_when_its_value_settles() {
    let zero = Duration::ZERO;
    let settled = |reads: Vec<Option<&str>>| {
        let mut reads = reads.into_iter().map(|read| read.map(str::to_owned));
        let shows = |now: &str| toggle_press_shows("AXRadioButton", "0", now);
        settled_value(&silent(), shows, || reads.next().flatten(), zero, zero)
    };
    assert_eq!(settled(vec![Some("1"), Some("1")]), Some("1".to_owned()));
    assert_eq!(settled(vec![Some("1"), Some("0")]), None, "flickered back");
    assert_eq!(settled(vec![Some("1"), None]), None, "second read failed");
    assert_eq!(settled(vec![Some("0")]), None, "never moved");
    assert_eq!(settled(vec![None]), None, "unreadable");
}

// ── Selection and focus ──────────────────────────────────────────────────────

#[test]
fn plain_click_requires_selected_readback() {
    assert!(selection_readback_confirms(false, true, false, true));
    assert!(selection_readback_confirms(true, true, false, true));
    assert!(!selection_readback_confirms(false, false, false, true));
}

#[test]
fn modified_click_requires_a_transition_and_preserves_prior_selection() {
    assert!(selection_readback_confirms(false, true, true, true));
    assert!(selection_readback_confirms(true, false, true, true));
    assert!(!selection_readback_confirms(true, true, true, true));
    assert!(!selection_readback_confirms(false, true, true, false));
}

#[test]
fn a_text_input_in_web_content_waits_for_dom_focus() {
    assert!(needs_web_focus_settle("AXPress", "AXTextField", || true));
    assert!(needs_web_focus_settle("AXPress", "AXTextArea", || true));
    assert!(!needs_web_focus_settle("AXPress", "AXTextField", || false));
    for (action, role) in [("AXShowMenu", "AXTextField"), ("AXPress", "AXButton")] {
        let unread = || panic!("ancestors are not read for {action} on {role}");
        assert!(!needs_web_focus_settle(action, role, unread));
    }
}

/// The driver asks for a web field's focus after the press is over, a few times
/// at most.
#[test]
fn focus_is_requested_after_the_press_and_retried_a_few_times() {
    let due = |elapsed, attempts, last: Option<u64>| {
        let ms = Duration::from_millis;
        focus_request_due(ms(elapsed), attempts, last.map(ms))
    };
    assert!(!due(39, 0, None) && due(40, 0, None));
    assert!(!due(80, 1, Some(40)) && due(100, 1, Some(40)));
    assert!(due(300, 3, Some(240)) && !due(900, 4, Some(240)));
}

#[test]
fn a_click_on_a_text_field_means_focus() {
    for role in [
        "AXTextField",
        "AXTextArea",
        "AXSecureTextField",
        "AXComboBox",
    ] {
        assert!(is_text_entry_role(role), "{role}");
    }
    for role in ["AXButton", "AXStaticText", "AXCell", ""] {
        assert!(!is_text_entry_role(role), "{role}");
    }
}

// ── Results ──────────────────────────────────────────────────────────────────

#[test]
fn a_hit_test_press_says_what_it_acted_on_and_what_changed() {
    let quiet = Changes::no_change();
    let pressed = hit_test_press(HitTestPress::Acted, false, &quiet);
    assert_eq!(
        pressed.summary,
        "✅ PX hit-test pressed the background element via AX."
    );
    assert_eq!(pressed.record.effect, ActionEffect::Unverifiable);

    let changed = Changes {
        foreground_changed: true,
        ..Changes::no_change()
    };
    let focused = hit_test_press(HitTestPress::Acted, true, &changed);
    assert_eq!(
        focused.summary,
        format!(
            "✅ PX hit-test focused the background element via AX.{}",
            changed.result_suffix()
        )
    );

    let popup = HitTestPress::WebPopupItem {
        role: "AXMenuItem".to_owned(),
        unchanged: true,
    };
    let popup = hit_test_press(popup, false, &quiet);
    assert_eq!(popup.record.effect, ActionEffect::SuspectedNoop);
    assert!(popup.summary.ends_with(BACKGROUND_WEB_NOOP_NOTE));
}

#[test]
fn a_link_clicked_by_pixel_says_so_and_claims_nothing() {
    let label = format_element_origin_label(3, "AXLink", Some("Manage..."), None);
    assert_eq!(label, "[3] AXLink \"Manage...\"");
    let described = format_element_origin_label(3, "AXLink", None, Some("Opens settings"));
    assert_eq!(described, "[3] AXLink \"Opens settings\"");
    let unnamed = format_element_origin_label(3, "AXLink", Some(""), None);
    assert_eq!(unnamed, "[3] AXLink");
    let message = |origin| {
        let route = PixelClickRoute::BackgroundPid;
        format_pixel_click_message("click", "to pid 42", origin, route)
    };
    let from_link = message(Some(&label));
    assert!(from_link.contains("at [3] AXLink \"Manage...\" center"));
    assert!(from_link.contains("element advertises no AXPress"));
    assert!(from_link.contains("not driver-verified"));
    assert!(!message(None).contains("element advertises no AXPress"));
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::{element::*, hit_test::*, link::*, *};

mod web_focus_settle_tests {
    use super::{focus_request_due, needs_web_focus_settle};
    use std::time::Duration;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// A press on a web textarea leaves focus where it was; the driver has to
    /// ask for it, but not while WebKit is still handling the press.
    #[test]
    fn the_first_focus_request_waits_out_the_press() {
        assert!(!focus_request_due(ms(0), 0, None));
        assert!(!focus_request_due(ms(39), 0, None));
        assert!(focus_request_due(ms(40), 0, None));
    }

    #[test]
    fn a_missed_focus_request_is_retried_a_few_times_then_dropped() {
        assert!(!focus_request_due(ms(80), 1, Some(ms(40))));
        assert!(focus_request_due(ms(100), 1, Some(ms(40))));
        assert!(focus_request_due(ms(300), 3, Some(ms(240))));
        assert!(!focus_request_due(ms(900), 4, Some(ms(240))));
    }

    #[test]
    fn a_text_input_in_web_content_waits_for_dom_focus() {
        assert!(needs_web_focus_settle("AXPress", "AXTextField", || true));
        assert!(needs_web_focus_settle("AXPress", "AXTextArea", || true));
    }

    #[test]
    fn a_native_text_input_does_not_wait() {
        assert!(!needs_web_focus_settle("AXPress", "AXTextField", || false));
    }

    #[test]
    fn only_a_press_on_a_text_input_is_considered() {
        for (action, role) in [
            ("AXShowMenu", "AXTextField"),
            ("AXPress", "AXButton"),
            ("AXPress", "AXCheckBox"),
        ] {
            assert!(!needs_web_focus_settle(action, role, || {
                panic!("ancestors are not read for {action} on {role}")
            }));
        }
    }
}

mod text_entry_click_tests {
    use super::is_text_entry_role;

    #[test]
    fn a_click_on_a_text_entry_role_means_focus() {
        for role in [
            "AXTextField",
            "AXTextArea",
            "AXSecureTextField",
            "AXSearchField",
            "AXComboBox",
            "AXDateField",
            "AXTimeField",
        ] {
            assert!(is_text_entry_role(role), "{role}");
        }
    }

    #[test]
    fn a_click_on_any_other_role_keeps_its_press() {
        for role in [
            "AXButton",
            "AXStaticText",
            "AXCheckBox",
            "AXRow",
            "AXCell",
            "",
        ] {
            assert!(!is_text_entry_role(role), "{role}");
        }
    }
}

mod selection_fallback_tests {
    use super::{selection_readback_confirms, Aim};

    #[test]
    fn selection_pixel_uses_container_center_in_both_coordinate_spaces() {
        let bounds = crate::windows::WindowBounds {
            x: 100.0,
            y: 80.0,
            width: 640.0,
            height: 480.0,
        };
        assert_eq!(
            Aim::over(7, (360.0, 240.0), &bounds),
            Aim::in_window(7, (360.0, 240.0), (260.0, 160.0))
        );
    }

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
}

mod delivery_tests {
    use super::*;
    use crate::{
        events::AxWait,
        os::{
            gate::{self, gate_refusal},
            testing::Published,
        },
        window_change_detector::Changes,
    };
    use cua_driver_core::{
        action_record::{ActionEffect, ActualDelivery, EscalationKind, EvidenceKind},
        os_backend::Note,
    };

    #[test]
    fn element_multi_clicks_preserve_the_gesture_unless_ax_open_is_advertised() {
        let open = ["AXOpen".to_owned()];
        assert!(!needs_pointer("left", 2, &open));
        assert!(needs_pointer("left", 2, &[]));
        assert!(needs_pointer("left", 3, &open));
        assert!(needs_pointer("middle", 1, &open));
        assert!(!needs_pointer("right", 1, &open));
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

    fn window(window_id: u32) -> crate::window_change_detector::WindowEvent {
        crate::window_change_detector::WindowEvent {
            window_id,
            pid: 1,
            app_name: "App".into(),
            title: String::new(),
        }
    }

    fn pressed(
        verified: bool,
        suspicion: Option<NoopSuspicion>,
        changes: &Changes,
    ) -> DeliveryOutcome {
        let transport = ActionTransport::MacosAxAction;
        let mut sent = DeliveryOutcome::sent(transport, ActualDelivery::Background);
        if verified {
            sent = sent.verified(EvidenceKind::AccessibilityReadback, "the value moved");
        }
        ax_click_outcome(sent, suspicion, changes)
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
            for quiet in [&Changes::no_change(), &earlier] {
                let sent = pressed(false, Some(suspicion), quiet);
                assert_eq!(sent.record.effect, ActionEffect::SuspectedNoop);
                assert_eq!(escalation(&sent), Some(rung));
            }
            let sent = pressed(false, Some(suspicion), &opened);
            assert_eq!(sent.record.effect, ActionEffect::Unverifiable);
            assert_eq!(escalation(&sent), None);
            assert!(matches!(sent.notes[..], [Note::Changes(_)]));

            let sent = pressed(true, Some(suspicion), &Changes::no_change());
            assert_eq!(sent.record.effect, ActionEffect::Confirmed);
            assert!(sent.record.validate().is_ok());
            assert_eq!(escalation(&sent), None);
        }
        let sent = pressed(false, None, &Changes::no_change());
        assert_eq!(sent.record.effect, ActionEffect::Unverifiable);
        assert_eq!(escalation(&sent), None);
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

    /// A press the driver confirmed, or one it has no evidence against, never
    /// reads as a no-op.
    #[test]
    fn noop_suspicion_needs_evidence() {
        let outcome = |unadvertised, verified| {
            let transport = ActionTransport::MacosAxAction;
            let mut sent = DeliveryOutcome::sent(transport, ActualDelivery::Background);
            if verified {
                sent = sent.verified(EvidenceKind::AccessibilityReadback, "the value moved");
            }
            Clicked {
                unadvertised,
                ..Clicked::from(sent)
            }
        };
        assert_eq!(outcome(false, false).noop_suspicion(), None);
        assert_eq!(
            outcome(true, false).noop_suspicion(),
            Some(NoopSuspicion::UnadvertisedAction)
        );
        assert_eq!(outcome(true, true).noop_suspicion(), None);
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

    /// Only errors an app returns after acting qualify; errors that mean the
    /// request never reached the app keep failing (#3835).
    #[test]
    fn only_errors_an_app_returns_after_acting_qualify() {
        assert!(press_error_may_have_acted(-25200));
        assert!(press_error_may_have_acted(-25205));
        assert!(press_error_may_have_acted(-25206));
        for refused in [-25201, -25202, -25204, -25211] {
            assert!(!press_error_may_have_acted(refused), "{refused}");
        }
    }

    #[test]
    fn only_dispatched_errors_qualify_for_opened_sheet_recovery() {
        for may_have_opened in [-25200, -25204, -25205, -25206] {
            assert!(
                press_error_may_have_opened_sheet(may_have_opened),
                "{may_have_opened}"
            );
        }
        for never_dispatched in [-25201, -25202, -25211] {
            assert!(
                !press_error_may_have_opened_sheet(never_dispatched),
                "{never_dispatched}"
            );
        }
    }

    #[test]
    fn only_a_window_open_before_the_press_counts_as_closed_or_sheet_blocked_by_it() {
        let tick = std::time::Duration::from_millis(1);
        assert_eq!(
            press_window_outcome(&[7], |_| false, || false, tick, tick),
            Some(ErroringPressWindowOutcome::Closed(7))
        );
        assert_eq!(
            press_window_outcome(&[7], |_| true, || true, tick, tick),
            Some(ErroringPressWindowOutcome::OpenedSheet)
        );
        // Already gone before the press: not its doing, and not even polled.
        let polled = || panic!("a window missing before the press must not be polled");
        assert_eq!(
            press_window_outcome(&[], |_| polled(), polled, tick, tick),
            None
        );
    }

    /// #10318: pressing an alert button through a snapshot of the window the
    /// alert is attached to closes the alert, not that window.
    #[test]
    fn a_sheet_button_addressed_through_the_parent_window_closes_its_own_sheet() {
        let tick = std::time::Duration::from_millis(1);
        let (parent, alert) = (596, 597);
        assert_eq!(
            press_window_outcome(&[alert, parent], |id| *id == parent, || false, tick, tick),
            Some(ErroringPressWindowOutcome::Closed(alert))
        );
        assert_eq!(
            press_window_outcome(&[alert, parent], |_| true, || false, tick, tick),
            None,
            "the alert is still open"
        );
    }

    #[test]
    fn a_window_that_closes_or_opens_a_sheet_late_counts_and_an_unchanged_one_does_not() {
        let tick = std::time::Duration::from_millis(1);
        let mut close_reads = 0;
        assert_eq!(
            press_window_outcome(
                &[7],
                |_| {
                    close_reads += 1;
                    close_reads < 3
                },
                || false,
                std::time::Duration::from_secs(30),
                tick,
            ),
            Some(ErroringPressWindowOutcome::Closed(7))
        );
        let mut sheet_reads = 0;
        assert_eq!(
            press_window_outcome(
                &[7],
                |_| true,
                || {
                    sheet_reads += 1;
                    sheet_reads >= 3
                },
                std::time::Duration::from_secs(30),
                tick,
            ),
            Some(ErroringPressWindowOutcome::OpenedSheet)
        );
        // Closing takes precedence over sheet detection on the same tick.
        assert_eq!(
            press_window_outcome(
                &[7],
                |_| false,
                || panic!("a closed window must return Closed before checking sheet state"),
                std::time::Duration::from_secs(30),
                tick,
            ),
            Some(ErroringPressWindowOutcome::Closed(7))
        );
        assert_eq!(
            press_window_outcome(
                &[7],
                |_| true,
                || false,
                std::time::Duration::from_millis(5),
                tick,
            ),
            None
        );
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
            kAXErrorAttributeUnsupported, kAXErrorFailure, kAXErrorInvalidUIElement,
            kAXErrorSuccess,
        };
        let ms = std::time::Duration::from_millis;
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
        let zero = std::time::Duration::ZERO;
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

    /// Surface 5: schema must advertise the new `button` field with the three
    /// canonical values and default to "left". Hermes / Codex / Claude Code
    /// consumers branch on this enum being present.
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

    /// Regression for the Swift→Rust port gap: only a raw background left
    /// click with an exact window may intentionally activate the target
    /// without raising it. Other background buttons retain strict suppression,
    /// and the explicit foreground rung owns its separate activation.
    #[test]
    fn raw_background_left_click_restores_focus_without_raise_policy() {
        assert_eq!(
            pixel_activation_policy("left", false, true, PixelClickRoute::BackgroundPid),
            PixelActivationPolicy::AllowTargetWithoutRaise
        );
        assert_eq!(
            pixel_activation_policy("left", false, false, PixelClickRoute::BackgroundPid),
            PixelActivationPolicy::SuppressTarget
        );
        assert_eq!(
            pixel_activation_policy("right", false, true, PixelClickRoute::BackgroundPid),
            PixelActivationPolicy::SuppressTarget
        );
        assert_eq!(
            pixel_activation_policy("middle", false, true, PixelClickRoute::BackgroundPid),
            PixelActivationPolicy::SuppressTarget
        );
        assert_eq!(
            pixel_activation_policy("left", true, true, PixelClickRoute::ForegroundHid),
            PixelActivationPolicy::ForegroundAssist
        );
        assert_eq!(
            pixel_activation_policy("left", false, true, PixelClickRoute::BackgroundJavaAwt),
            PixelActivationPolicy::SuppressTarget,
            "Java AWT receives background clicks without activate-without-raise"
        );
    }

    #[test]
    fn a_gate_covers_the_pointer_only_when_read_at_once_unchanged_and_visible() {
        use cua_driver_core::background_input::{
            BackgroundTargetFacts, ElementAncestry, WindowServerOwnership,
        };
        let gate = |retried, app_hidden| gate::Admitted {
            under_lock: false,
            retried,
            window: None,
            focused_window: None,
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
        assert!(gate_covers_pointer(&gate(false, false), 42, 10, 12));
        assert!(!gate_covers_pointer(&gate(false, false), 42, 10, 13));
        assert!(!gate_covers_pointer(&gate(true, false), 42, 10, 12));
        assert!(!gate_covers_pointer(&gate(false, true), 42, 10, 12));
    }

    #[test]
    fn foreground_hid_click_maps_dead_and_mismatched_windows_to_structured_refusals() {
        let pid = std::process::id() as libc::pid_t;
        let start = std::time::Instant::now();
        let missing = ForegroundTarget::hid(pid, 0)
            .run(|| -> anyhow::Result<()> { panic!("must not click in a closed window") })
            .unwrap_err();
        assert!(
            start.elapsed() < std::time::Duration::from_millis(200),
            "dead window must fail fast without waiting for focus settle"
        );

        let mismatch: anyhow::Error = crate::input::skylight::check_window_owner_from(
            42,
            122,
            crate::windows::WindowOwner::ForeignPid {
                owner_pid: 99,
                owner_app_name: "Browser".into(),
            },
        )
        .unwrap_err()
        .into();

        let px_missing = pixel_click_error(pid, 0, PixelClickRoute::ForegroundHid, &missing);
        let px_missing_body = px_missing.fields();
        assert_eq!(px_missing_body["code"], "window_not_found");
        assert_eq!(px_missing_body["effect"], "refused");
        assert_eq!(px_missing_body["dispatched"], false);
        assert_eq!(px_missing_body["pid"], pid);
        assert_eq!(px_missing_body["window_id"], 0);

        let px_mismatch = pixel_click_error(42, 122, PixelClickRoute::ForegroundHid, &mismatch);
        let px_mismatch_body = px_mismatch.fields();
        assert_eq!(px_mismatch_body["code"], "window_pid_mismatch");
        assert_eq!(px_mismatch_body["effect"], "refused");
        assert_eq!(px_mismatch_body["dispatched"], false);
        assert_eq!(px_mismatch_body["pid"], 42);
        assert_eq!(px_mismatch_body["window_id"], 122);
        assert_eq!(px_mismatch_body["owner_pid"], 99);
        assert_eq!(px_mismatch_body["owner_app_name"], "Browser");

        let px_other = pixel_click_error(
            42,
            7,
            PixelClickRoute::ForegroundHid,
            &anyhow::anyhow!("window never focused"),
        );
        assert_eq!(px_other.code().as_deref(), Some("foreground_unavailable"));

        let el_missing = click_refusal(pid, 0, true, &missing).expect("refusal");
        let el_missing_body = el_missing.fields();
        assert_eq!(el_missing_body["code"], "window_not_found");
        assert_eq!(el_missing_body["effect"], "refused");
        assert_eq!(el_missing_body["dispatched"], false);
        assert_eq!(el_missing_body["window_id"], 0);

        let el_mismatch = click_refusal(42, 122, true, &mismatch).expect("refusal");
        let el_mismatch_body = el_mismatch.fields();
        assert_eq!(el_mismatch_body["code"], "window_pid_mismatch");
        assert_eq!(el_mismatch_body["owner_pid"], 99);
        assert_eq!(el_mismatch_body["window_id"], 122);

        assert!(click_refusal(42, 7, true, &anyhow::anyhow!("window never focused")).is_none());
    }

    #[test]
    fn a_hit_test_press_says_what_it_acted_on_and_what_changed() {
        let quiet = Changes::no_change();
        let pressed = hit_test_press(HitTestPress::Acted, false, &quiet);
        assert_eq!(pressed.action.as_deref(), Some("AXPress"));
        assert!(pressed.notes.is_empty());
        assert_eq!(pressed.record.effect, ActionEffect::Unverifiable);

        let changed = Changes {
            foreground_changed: true,
            ..Changes::no_change()
        };
        let focused = hit_test_press(HitTestPress::Acted, true, &changed);
        assert_eq!(focused.action.as_deref(), Some("AXFocused"));
        assert!(matches!(focused.notes[..], [Note::Changes(_)]));

        let popup = HitTestPress::WebPopupItem {
            role: "AXMenuItem".to_owned(),
            unchanged: true,
        };
        let popup = hit_test_press(popup, false, &quiet);
        assert_eq!(popup.record.effect, ActionEffect::SuspectedNoop);
        assert_eq!(
            escalation(&popup),
            Some(EscalationKind::RetryWithForegroundDelivery)
        );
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

    #[test]
    fn link_click_routes_to_pixel_only_for_confirmed_press_without_axpress() {
        let empty: Vec<String> = vec![];
        let menu_only = vec!["AXShowMenu".to_owned()];
        let press = vec!["AXPress".to_owned()];
        let press_and_menu = vec!["AXShowMenu".to_owned(), "AXPress".to_owned()];
        let custom = vec!["Name:Open\nTarget:0x0\nSelector:(null)".to_owned()];

        for action in ["press", "click", "AXPress"] {
            assert!(
                should_route_link_click_to_pixel(action, "left", "AXLink", &empty, true),
                "{action} on actionless AXLink"
            );
            assert!(
                should_route_link_click_to_pixel(action, "left", "AXLink", &menu_only, true),
                "{action} on menu-only AXLink"
            );
            assert!(
                should_route_link_click_to_pixel(action, "left", "AXLink", &custom, true),
                "{action} on custom-only AXLink"
            );
            assert!(
                !should_route_link_click_to_pixel(action, "left", "AXLink", &press, true),
                "{action} on pressable AXLink stays on AXPress"
            );
            assert!(!should_route_link_click_to_pixel(
                action,
                "left",
                "AXLink",
                &press_and_menu,
                true
            ));
            assert!(
                !should_route_link_click_to_pixel(action, "left", "AXLink", &empty, false),
                "{action} with unconfirmed action read fails closed"
            );
            // Right-button press aliases rewrite to show_menu and never route to a left pixel click.
            let rewritten = resolve_element_click_action("right", action.to_owned());
            assert_eq!(rewritten, "show_menu", "right + {action}");
            assert!(!should_route_link_click_to_pixel(
                &rewritten, "right", "AXLink", &empty, true
            ));
            assert!(!should_route_link_click_to_pixel(
                action, "right", "AXLink", &empty, true
            ));
            assert_eq!(
                resolve_element_click_action("left", action.to_owned()),
                action
            );
        }
        assert_eq!(resolve_element_click_action("right", "open".into()), "open");
        assert_eq!(
            resolve_element_click_action("right", "show_menu".into()),
            "show_menu"
        );

        // Middle-click, non-left buttons, non-press actions, and other roles stay on their own paths.
        for button in ["right", "middle", ""] {
            assert!(
                !should_route_link_click_to_pixel("press", button, "AXLink", &empty, true),
                "button={button} must not reroute to left pixel click"
            );
        }
        for action in ["show_menu", "right_click", "open", "confirm", "pick"] {
            assert!(
                !should_route_link_click_to_pixel(action, "left", "AXLink", &empty, true),
                "{action} must not reroute to left pixel click"
            );
        }
        for role in ["AXButton", "AXStaticText", "AXTextField", "AXGroup"] {
            assert!(
                !should_route_link_click_to_pixel("press", "left", role, &empty, true),
                "{role}"
            );
        }
    }

    #[test]
    fn element_originated_pixel_clicks_skip_background_ax_hit_test() {
        let none: Vec<String> = vec![];
        let cmd = vec!["cmd".to_owned()];
        assert!(should_run_px_hit_test(false, "left", 1, &none));
        assert!(!should_run_px_hit_test(true, "left", 1, &none));
        assert!(!should_run_px_hit_test(false, "right", 1, &none));
        assert!(!should_run_px_hit_test(false, "left", 2, &none));
        assert!(!should_run_px_hit_test(false, "left", 1, &cmd));
    }

    #[test]
    fn pixel_target_window_prefers_covering_sheet_own_id() {
        use crate::ax::exact_target::AxWindowId;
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

    #[test]
    fn pixel_click_origin_label_message_and_element_refusals_preserve_contracts() {
        assert_eq!(
            link_label(3, "AXLink", Some("Manage Hide My Email..."), None),
            "[3] AXLink \"Manage Hide My Email...\""
        );
        assert_eq!(
            link_label(3, "AXLink", None, Some("Opens settings")),
            "[3] AXLink \"Opens settings\""
        );
        assert_eq!(link_label(3, "AXLink", Some(""), None), "[3] AXLink");

        let sheet_err = anyhow::Error::new(StaleTarget::SheetBlocked).context("wrapped");
        let sheet = click_refusal(42, 7, true, &sheet_err).expect("sheet refusal");
        assert_eq!(sheet.fields()["refusal"]["code"], "stale_element_token");

        let id_err = anyhow::Error::new(StaleTarget::IdentityChanged).context("wrapped");
        let id = click_refusal(42, 7, false, &id_err).expect("identity refusal");
        assert_eq!(id.fields()["refusal"]["code"], "stale_element_token");

        let disabled_err = anyhow::Error::new(crate::input::ax_actions::ElementDisabled {
            action: "AXPress".into(),
        })
        .context("wrapped");
        let disabled = click_refusal(42, 7, true, &disabled_err).expect("disabled refusal");
        assert_eq!(disabled.code().as_deref(), Some("element_disabled"));

        let hidden_err = anyhow::Error::new(LinkPointRefusal::NotVisible(
            "click: [3] AXLink is not visible".into(),
        ))
        .context("wrapped");
        let hidden = click_refusal(42, 7, true, &hidden_err).expect("hidden link refusal");
        assert_eq!(hidden.to_string(), "click: [3] AXLink is not visible");

        let missing_win_err = anyhow::Error::new(LinkPointRefusal::WindowNotFound { window_id: 7 });
        assert!(click_refusal(42, 7, true, &missing_win_err).is_some());

        assert!(click_refusal(42, 7, false, &anyhow::anyhow!("other")).is_none());
    }

    #[test]
    fn resolve_link_point_enforces_scroll_viewport_inside_window_bounds() {
        #[derive(Clone, Copy)]
        struct Node {
            parent: Option<usize>,
            role: Option<&'static str>,
            rect: Option<[f64; 4]>,
        }
        // Window is [100, 100, 400, 400] (screen x: 100..500, y: 100..500).
        // Toolbar occupies y: 100..160, footer occupies y: 440..500.
        // Outer scroll area: [100, 160, 400, 280] (y: 160..440).
        // Inner scroll area: [120, 200, 200, 180] (x: 120..320, y: 200..380).
        // WebArea: [100, 160, 400, 240] (y: 160..400).
        let window_bounds = crate::windows::WindowBounds {
            x: 100.0,
            y: 100.0,
            width: 400.0,
            height: 400.0,
        };
        let tree = [
            // 0: AXWindow
            Node {
                parent: None,
                role: Some("AXWindow"),
                rect: Some([100.0, 100.0, 400.0, 400.0]),
            },
            // 1: AXScrollArea (outer)
            Node {
                parent: Some(0),
                role: Some("AXScrollArea"),
                rect: Some([100.0, 160.0, 400.0, 280.0]),
            },
            // 2: AXGroup with small rect (must NOT clip — not a scroll/web area)
            Node {
                parent: Some(1),
                role: Some("AXGroup"),
                rect: Some([100.0, 160.0, 10.0, 10.0]),
            },
            // 3: AXStaticText
            Node {
                parent: Some(2),
                role: Some("AXStaticText"),
                rect: None,
            },
            // 4: AXLink under single scroll area
            Node {
                parent: Some(3),
                role: Some("AXLink"),
                rect: None,
            },
            // 5: AXScrollArea (inner)
            Node {
                parent: Some(1),
                role: Some("AXScrollArea"),
                rect: Some([120.0, 200.0, 200.0, 180.0]),
            },
            // 6: AXLink under nested scroll areas
            Node {
                parent: Some(5),
                role: Some("AXLink"),
                rect: None,
            },
            // 7: AXScrollArea without a frame (must be skipped)
            Node {
                parent: Some(0),
                role: Some("AXScrollArea"),
                rect: None,
            },
            // 8: AXLink under frameless scroll area
            Node {
                parent: Some(7),
                role: Some("AXLink"),
                rect: None,
            },
            // 9: AXWebArea
            Node {
                parent: Some(0),
                role: Some("AXWebArea"),
                rect: Some([100.0, 160.0, 400.0, 240.0]),
            },
            // 10: AXLink under AXWebArea
            Node {
                parent: Some(9),
                role: Some("AXLink"),
                rect: None,
            },
            // 11: AXSheet inside outer AXScrollArea (walk must stop at AXSheet)
            Node {
                parent: Some(1),
                role: Some("AXSheet"),
                rect: None,
            },
            // 12: AXLink inside AXSheet
            Node {
                parent: Some(11),
                role: Some("AXLink"),
                rect: None,
            },
            // 13: AXScrollArea that extends beyond outer scroll area (y: 120..460)
            Node {
                parent: Some(1),
                role: Some("AXScrollArea"),
                rect: Some([100.0, 120.0, 400.0, 340.0]),
            },
            // 14: AXLink under inner-wider scroll area (outer clips y=140 and y=450)
            Node {
                parent: Some(13),
                role: Some("AXLink"),
                rect: None,
            },
        ];
        let resolve = |link: usize, center: Option<(f64, f64)>| {
            resolve_link_point_with(
                "[1] AXLink \"Docs\"",
                7,
                center,
                Some(window_bounds.clone()),
                |pt| {
                    find_clipping_viewport(
                        std::iter::successors(tree[link].parent, |&id: &usize| tree[id].parent),
                        pt,
                        |&id| tree[id].role.map(str::to_owned),
                        |&id| tree[id].rect,
                    )
                },
            )
        };

        let refusal = |link, center| resolve(link, center).expect_err("must refuse").to_string();

        // Visible inside scroll area succeeds and returns both screen and window-local coords.
        assert_eq!(
            resolve(4, Some((250.0, 250.0))),
            Ok(Aim::in_window(7, (250.0, 250.0), (150.0, 150.0)))
        );
        // Scrolled behind toolbar (y=130) or footer (y=460) — still inside WindowBounds,
        // but clipped by enclosing AXScrollArea.
        for scrolled_out in [
            (250.0, 130.0),
            (250.0, 159.9),
            (250.0, 440.0),
            (250.0, 460.0),
        ] {
            let refused = refusal(4, Some(scrolled_out));
            assert!(
                refused.contains("outside enclosing AXScrollArea's 400×280 pt viewport"),
                "{scrolled_out:?}: {refused}"
            );
            assert!(refused.contains("Scroll it into view"), "{refused}");
        }
        // Nested scroll areas: visible in both succeeds; outside inner fails; outside outer fails.
        assert!(resolve(6, Some((200.0, 300.0))).is_ok());
        assert!(resolve(6, Some((350.0, 300.0))).is_err());
        assert!(resolve(14, Some((200.0, 140.0))).is_err());
        assert!(resolve(14, Some((200.0, 450.0))).is_err());
        // Frameless scroll area is skipped.
        assert!(resolve(8, Some((250.0, 130.0))).is_ok());
        // AXWebArea clips scrolled-out links.
        assert!(resolve(10, Some((250.0, 300.0))).is_ok());
        assert!(refusal(10, Some((250.0, 420.0))).contains("outside enclosing AXWebArea's"));
        // Walk stops at AXSheet boundary.
        assert!(resolve(12, Some((250.0, 130.0))).is_ok());
        // Missing center, missing window, and outside window bounds refuse cleanly.
        assert!(refusal(4, None).contains("no resolvable on-screen center"));
        assert!(refusal(4, Some((f64::NAN, 250.0))).contains("no resolvable on-screen center"));
        assert_eq!(
            resolve_link_point_with("[1] AXLink", 7, Some((250.0, 250.0)), None, |_| None),
            Err(LinkPointRefusal::WindowNotFound { window_id: 7 })
        );
        let outside = refusal(4, Some((50.0, 250.0)));
        assert!(
            outside.contains("(-50.0, 150.0) pt lies outside window 7's"),
            "{outside}"
        );
    }

    #[test]
    fn pre_click_snapshot_reuses_single_capture_and_keeps_structured_refusals() {
        use cua_driver_core::background_input::{
            decide_background_input, BackgroundInputDecision, BackgroundTargetFacts,
            ElementAncestry, ExactWindowTarget, WindowServerOwnership,
        };

        let make_desc = |window_id, pid, layer, title: &str| crate::windows::WindowDescription {
            window_id,
            pid,
            app_name: "App".into(),
            title: title.into(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            layer,
            is_on_screen: true,
            alpha: 1.0,
        };

        let mut cache = crate::windows::OnScreenWindows::default();
        let mut captures = 0usize;
        let first_slice = cache.get_or_capture_with(|| {
            captures += 1;
            vec![make_desc(1, 10, 0, "Front"), make_desc(2, 42, 0, "Target")]
        });
        assert!(stacked(first_slice).covered(42, 2));
        let reused = cache.as_deref().expect("snapshot remains cached");
        assert!(!stacked(reused).raised(42, 10));
        assert_eq!(
            crate::windows::frontmost_visible_layer0_window_id(reused, 10),
            Some(1)
        );
        assert_eq!(captures, 1);

        // Clearing across a sleeping/mutating boundary forces a fresh capture.
        cache.clear();
        let refreshed = cache.get_or_capture_with(|| {
            captures += 1;
            vec![make_desc(9, 42, 101, ""), make_desc(2, 42, 0, "Target")]
        });
        assert_eq!(refreshed.len(), 2);
        assert_eq!(captures, 2);

        // Structured refusal for off-Space background target.
        let off_space_facts = BackgroundTargetFacts {
            window_server: WindowServerOwnership::SamePid,
            ax_window_present: false,
            target_minimized: None,
            app_hidden: Some(false),
            competing_keyboard_destinations: 0,
            element: ElementAncestry::NotAddressed,
            screen_locked: false,
            locked_on_screen_siblings: None,
            app_unresponsive: false,
        };
        let BackgroundInputDecision::Refuse(refusal) = decide_background_input(
            ExactWindowTarget {
                pid: 42,
                window_id: 2,
            },
            &off_space_facts,
            BackgroundAction::WindowPointer,
        ) else {
            panic!("off-Space target must refuse");
        };
        let off_space = gate_refusal(42, 2, refusal);
        let off_space_body = off_space.fields();
        assert_eq!(off_space_body["code"], "off_space_or_ax_unresolved");
        assert_eq!(off_space_body["effect"], "refused");

        // Structured refusal for missing / foreign-PID foreground targets.
        let missing_err: anyhow::Error = crate::input::skylight::check_window_owner_from(
            42,
            2,
            crate::windows::WindowOwner::Unknown,
        )
        .unwrap_err()
        .into();
        let missing = pixel_click_error(42, 2, PixelClickRoute::ForegroundHid, &missing_err);
        assert_eq!(missing.code().as_deref(), Some("window_not_found"));

        let mismatch_err: anyhow::Error = crate::input::skylight::check_window_owner_from(
            42,
            2,
            crate::windows::WindowOwner::ForeignPid {
                owner_pid: 99,
                owner_app_name: "Other".into(),
            },
        )
        .unwrap_err()
        .into();
        let mismatch = pixel_click_error(42, 2, PixelClickRoute::ForegroundHid, &mismatch_err);
        assert_eq!(mismatch.code().as_deref(), Some("window_pid_mismatch"));
    }

    #[test]
    fn click_timings_serialize_and_gate_slow_warning() {
        let fast = ClickTimings {
            aim: 4,
            aim_px_frame: 3,
            aim_gate: 2,
            aim_gate_gathers: 1,
            aim_gate_ax_ms: None,
            aim_gate_lock_ms: None,
            aim_gate_stop: None,
            menu_check: 2,
            hit_test: 8,
            popup_and_route: 3,
            prefocus: 2,
            focus_enter: 5,
            deliver: 6,
            focus_restore: 51,
            watch_detect: 1,
            total: SLOW_CLICK_LOG_MS,
        };
        assert!(!should_log_slow_click_timings(&fast));
        let rendered = serde_json::to_value(fast).expect("serialize click timings");
        assert_eq!(rendered["aim"], 4);
        assert_eq!(rendered["aim_px_frame"], 3);
        assert_eq!(rendered["aim_gate"], 2);
        assert_eq!(rendered["aim_gate_gathers"], 1);
        assert_eq!(rendered["popup_and_route"], 3);
        assert_eq!(rendered["prefocus"], 2);
        assert_eq!(rendered["focus_enter"], 5);
        assert_eq!(rendered["deliver"], 6);
        assert_eq!(rendered["focus_restore"], 51);
        assert_eq!(rendered["watch_detect"], 1);
        assert_eq!(rendered["total"], SLOW_CLICK_LOG_MS);

        let slow = ClickTimings {
            total: SLOW_CLICK_LOG_MS + 1,
            ..fast
        };
        assert!(should_log_slow_click_timings(&slow));
    }
}

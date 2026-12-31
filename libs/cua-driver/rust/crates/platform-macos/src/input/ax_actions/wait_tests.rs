// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use cua_driver_core::{
    action_record::{ActionEffect, ActionTransport, ActualDelivery},
    desktop_state::Event,
};
use std::cell::Cell;

const WINDOW: Window = Window { pid: 42, id: 7 };

/// Publish notices during a read, the race most likely to lose a wake.
/// A zero-duration park checks the real broadcast. Advance virtual time
/// only when a silent observer would have needed the fallback timer.
fn simulate<T>(
    state: &DesktopState,
    mut read: impl FnMut(Duration) -> Option<T>,
) -> (Option<T>, Duration) {
    let elapsed = Cell::new(Duration::ZERO);
    let result = read_on_change(
        state,
        || read(elapsed.get()),
        |epoch, gap| {
            if elapsed.get() >= MENU_COMMIT {
                return None;
            }
            let notified = changed(state, epoch, Instant::now());
            if !notified {
                elapsed.set((elapsed.get() + gap).min(MENU_COMMIT));
            }
            Some(notified)
        },
    );
    (result, elapsed.get())
}

fn popup(open: bool, shown: &str) -> Option<MenuCommit> {
    menu_commit(
        Some(0),
        Some("Medium"),
        || Some(open),
        || Some(shown.into()),
    )
}

#[test]
fn a_dismissed_menu_needs_no_notice_or_timer() {
    let state = DesktopState::default();
    let mut reads = 0;
    let result = simulate(&state, |_| {
        reads += 1;
        popup(false, "Medium")
    });
    assert_eq!(result, (Some(MenuCommit::Selected), Duration::ZERO));
    assert_eq!(reads, 1);
}

#[test]
fn a_menu_closed_during_readback_wakes_every_reader_and_verifies_the_choice() {
    let state = DesktopState::default();
    state.publish(Event::Connected);
    state.publish(Event::Menu(WINDOW, true));
    let before = state.snapshot();
    let mut closed_at = None;
    let (commit, time) = simulate(&state, |elapsed| {
        let open = state.snapshot().menu.is_some();
        if open && elapsed >= Duration::from_millis(280) {
            closed_at = Some(elapsed);
            state.publish(Event::Menu(WINDOW, false));
        }
        popup(open, if open { "Low" } else { "Medium" })
    });
    assert_eq!(Some(time), closed_at, "the close should have woken us");
    assert!(changed(&state, before.epoch, Instant::now()));
    let sent = DeliveryOutcome::sent(ActionTransport::MacosAxAction, ActualDelivery::Background);
    let result = commit.unwrap().confirm(sent);
    assert_eq!(result.record.effect, ActionEffect::Confirmed);
    assert_eq!(
        result.record.evidence[0].kind,
        EvidenceKind::AccessibilityReadback
    );
}

#[test]
fn repaint_traffic_does_not_spin_and_a_close_restarts_the_short_backoff() {
    let state = DesktopState::default();
    state.publish(Event::Connected);
    state.publish(Event::Menu(WINDOW, true));
    let mut reads = 0;
    let mut closed_at = None;
    let (commit, elapsed) = simulate(&state, |elapsed| {
        reads += 1;
        assert!(reads < 20, "a repaint forced an AX read");
        state.publish(Event::Paint(WINDOW.id));
        state.publish(Event::Cursor);
        if let Some(closed) = closed_at {
            return popup(false, if elapsed > closed { "Medium" } else { "Low" });
        }
        if elapsed >= Duration::from_millis(300) {
            closed_at = Some(elapsed);
            state.publish(Event::Menu(WINDOW, false));
        }
        popup(true, "Low")
    });
    assert_eq!(commit, Some(MenuCommit::Selected));
    assert_eq!(elapsed - closed_at.unwrap(), Duration::from_millis(5));
}

#[test]
fn close_before_value_commit_and_a_highlight_before_close_are_not_proof() {
    let state = DesktopState::default();
    state.publish(Event::Menu(WINDOW, true));
    let mut reads = 0;
    let (commit, elapsed) = simulate(&state, |_| {
        reads += 1;
        match reads {
            1 => {
                state.publish(Event::Menu(WINDOW, false));
                popup(true, "Medium")
            }
            2 => popup(false, "Low"),
            3 => popup(false, " Medium "),
            _ => panic!("read past the commit"),
        }
    });
    assert_eq!((commit, reads), (Some(MenuCommit::Selected), 3));
    assert!(elapsed > Duration::ZERO && elapsed < MENU_COMMIT);
}

#[test]
fn a_silent_or_disconnected_app_is_bounded_and_never_verified_on_timeout() {
    let state = DesktopState::default();
    state.publish(Event::Connected);
    let (commit, time) = simulate(&state, |elapsed| {
        popup(elapsed < Duration::from_millis(285), "Medium")
    });
    assert_eq!(commit, Some(MenuCommit::Selected));
    assert!((Duration::from_millis(285)..MENU_COMMIT).contains(&time));
    state.publish(Event::Disconnected);
    assert_eq!(
        simulate(&state, |_| popup(false, "Low")),
        (None, MENU_COMMIT)
    );
    assert_eq!(MENU_COMMIT, Duration::from_millis(600));
}

#[test]
fn aria_and_parentless_items_have_no_native_wait() {
    let never = || -> Option<()> { panic!("web item touched native AX") };
    assert!(native_menu(true, never, |_| unreachable!()).is_none());
    assert!(native_menu(false, || None::<()>, |_| unreachable!()).is_none());
    assert!(native_menu(false, || Some(()), |_| Some("AXGroup".into())).is_none());
    assert!(native_menu(false, || Some(()), |_| Some("AXMenu".into())).is_some());
}

#[test]
fn a_context_command_needs_only_native_menu_dismissal() {
    let state = DesktopState::default();
    state.publish(Event::Menu(WINDOW, true));
    let mut observations = [
        (Some(1), false),
        (None, false),
        (Some(0), true),
        (Some(0), false),
    ]
    .into_iter();
    let (commit, _) = simulate(&state, |_| {
        let (windows, visible) = observations.next().unwrap();
        if windows == Some(1) {
            state.publish(Event::Menu(WINDOW, false));
        }
        menu_commit(windows, None, || Some(visible), || panic!("no owner"))
    });
    assert_eq!(commit, Some(MenuCommit::Closed));
    assert_eq!(observations.len(), 0);
}

#[test]
fn set_value_uses_the_same_commit_check_for_closed_and_open_popups() {
    for (already_open, listed) in [(false, false), (true, true), (true, false), (false, true)] {
        let state = DesktopState::default();
        let opened = !listed && !already_open;
        let mut reads = 0;
        let commit = choose_popup_item(
            already_open,
            listed,
            || {
                assert!(opened);
                (vec![8], ())
            },
            |before, opening| {
                assert_eq!(opening.is_some(), opened);
                assert_eq!(before.contains(&8), opened);
                let (result, _) = simulate(&state, |_| {
                    reads += 1;
                    if reads == 1 {
                        state.publish(Event::Menu(WINDOW, false));
                        popup(false, "Low")
                    } else {
                        popup(false, "Medium")
                    }
                });
                Ok(result.unwrap())
            },
            |_| panic!("cancelling would abort the selection"),
        );
        assert_eq!((commit.unwrap(), reads), (MenuCommit::Selected, 2));
    }
}

#[test]
fn only_a_menu_opened_for_a_failed_choice_is_cancelled() {
    for already_open in [false, true] {
        let mut cancelled = false;
        let failure = choose_popup_item(
            already_open,
            false,
            || (vec![12], ()),
            |_, _| Err(Refusal::new(RefusalCode::InvalidArguments, "unlisted")),
            |before| {
                assert_eq!(before, &[12]);
                cancelled = true;
            },
        );
        assert_eq!(
            failure.unwrap_err().fault().unwrap().code,
            RefusalCode::InvalidArguments
        );
        assert_ne!(cancelled, already_open);
    }
}

/// A `<select>` in Chrome shows the choice while its native menu is open.
#[test]
fn only_an_open_menu_over_a_shown_choice_counts_as_left_open() {
    let left = |windows, open, shown: Option<&str>, wanted| {
        choice_left_open(windows, wanted, || open, || shown.map(str::to_owned))
    };
    assert!(left(Some(1), Some(true), Some(" plus "), "Plus"));
    // AppKit has not acted on the item yet.
    assert!(!left(Some(1), Some(true), Some("basic"), "plus"));
    assert!(!left(Some(1), Some(true), None, "plus"));
    assert!(!left(Some(1), Some(true), Some(""), ""));
    // Escape would reach the document without a menu to take it.
    let unread = || -> Option<bool> { panic!("read a popup with no menu window") };
    for windows in [Some(0), None] {
        assert!(!choice_left_open(windows, "plus", unread, || None));
    }
    for open in [Some(false), None] {
        assert!(!left(Some(1), open, Some("plus"), "plus"));
    }
}

#[test]
fn a_menu_left_open_is_dismissed_once_and_the_choice_checked_again() {
    // What the first wait found, whether the menu is left open before and
    // after the dismissal, and what the second check found.
    let finish = |committed, open: [bool; 2], rechecked| {
        let dismissed = Cell::new(0);
        let result = finish_popup_choice(
            committed,
            || open[dismissed.get()],
            || dismissed.set(dismissed.get() + 1),
            || rechecked,
        );
        (result, dismissed.get())
    };
    let selected = Some(MenuCommit::Selected);
    assert_eq!(finish(None, [true, false], selected), (selected, 1));
    let stuck = Some(MenuCommit::LeftOpen);
    assert_eq!(finish(None, [true, true], None), (stuck, 1));
    // Closed, but the popup no longer shows the choice.
    assert_eq!(finish(None, [true, false], None), (None, 1));
    // AppKit committed, or its menu may still act: nothing is dismissed.
    assert_eq!(finish(selected, [true, true], None), (selected, 0));
    assert_eq!(finish(None, [false, false], selected), (None, 0));
}

#[test]
fn a_menu_left_open_is_noted_and_never_verified() {
    let sent = DeliveryOutcome::sent(ActionTransport::MacosAxAction, ActualDelivery::Background);
    let result = MenuCommit::LeftOpen.confirm(sent);
    assert_ne!(result.record.effect, ActionEffect::Confirmed);
    assert!(result.record.evidence.is_empty());
}

#[test]
fn focus_wakes_the_read_but_only_the_responder_can_confirm_it() {
    let state = DesktopState::default();
    let mut reads = 0;
    let answer = simulate(&state, |_| {
        reads += 1;
        if reads <= 2 {
            state.publish(Event::Focus(WINDOW));
        }
        (reads == 3).then_some("focused")
    });
    assert_eq!(answer, (Some("focused"), Duration::ZERO));
    assert_eq!(state.snapshot().focus, Some(WINDOW));
}

#[test]
fn an_unreadable_window_list_is_not_a_closed_menu() {
    let timeout = Duration::ZERO;
    assert_eq!(wait_until_no_menu(|| Some(0), timeout), Some(true));
    assert_eq!(wait_until_no_menu(|| None, timeout), None);
    assert_eq!(wait_until_no_menu(|| Some(1), timeout), Some(false));
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::{
    action_record::{ActionEffect, ActionTransport, EvidenceKind},
    desktop_state::spawn_blocking,
    os_backend::{DeliveryOutcome, Refusal},
};
use serde_json::json;

use crate::atspi::native::{OptionPick, OptionPickSent};
use crate::input::delivery::DeliveryMode;

use super::impl_::{
    admit_keys, atspi_write, background_virtual_key, background_virtual_text, foreground_budget,
    input_refusal, non_ax_escalation, position_named_session_keyboard_cursor, prove_token_element,
    refuse_if_disabled, resolve_cursor_key, resolve_element_local_coords, spawn_blocking_bounded,
    stale_observed_element, values_agree, window_local_to_screen, with_cleanup_warning,
    with_focus_guard, x11_pixel_click_no_focus_steal,
};

impl super::backend::Native {
    pub(super) async fn deliver_set_value(
        &self,
        input: cua_driver_core::os_backend::Input<Self, String>,
    ) -> Result<DeliveryOutcome, Refusal> {
        let cua_driver_core::os_backend::Input {
            call,
            action: value,
            pid,
            element: resolved,
            ..
        } = input;
        let delivery = call.delivery;
        let xid = match &resolved {
            cua_driver_core::element_token::ResolvedElement::Element { window_id, .. } => {
                *window_id
            }
            _ => unreachable!("set_value validates element_token"),
        };
        admit_keys(pid, xid).await?;
        let token = prove_token_element(pid, &resolved, "set_value")
            .await?
            .ok_or_else(|| {
                Refusal::failed("set_value requires element_token to address the target element.")
            })?;
        refuse_if_disabled(pid, &resolved, "set_value").await?;
        let idx = token.index;
        let value_for_task = value.clone();
        let xid_opt = Some(xid);

        let cursor_id = resolve_cursor_key(&call);
        position_named_session_keyboard_cursor(
            &self.state,
            &call,
            pid,
            xid,
            Some(token.clone()),
            None,
            true,
        )
        .await;
        // 1. Focus-free accessibility write on the exact snapshot object.
        let target = token.clone();
        let (ax, guard) = atspi_write(
            "set_value",
            foreground_budget(0),
            delivery,
            pid,
            xid,
            move |_| crate::atspi::write_token_value(pid, &target, &value_for_task),
        )
        .await?;
        let ax_error = match ax {
            Ok(option) => {
                let value = option.as_deref().unwrap_or(&value);
                let readback = read_back(token).await;
                let outcome = set_value_outcome(idx, value, "ax", delivery, readback);
                return Ok(with_focus_guard(outcome, guard.as_ref()));
            }
            Err(error)
                if crate::atspi::native::is_no_value_route(&error)
                    || error.is::<crate::atspi::native::QtLineEditSetsText>() =>
            {
                error
            }
            Err(error) if crate::atspi::native::is_no_such_option(&error) => {
                return Err(no_such_option(idx, &error))
            }
            Err(error) if error.is::<OptionPickSent>() => {
                let readback = read_back(token).await;
                let outcome = set_value_outcome(idx, &value, "ax", delivery, readback);
                return Ok(pick_sent(outcome, &error));
            }
            Err(error) => {
                return Err(stale_observed_element("set_value", idx, &error)
                    .unwrap_or_else(|| input_refusal(error)))
            }
        };
        // 2. No accessibility write route. A combo box is opened with a click
        //    and the option picked from its popup (whose items only exist and
        //    act while it is open), then the popup is closed. Anything else is
        //    typed like a user would: click the field (real pointer), select
        //    all, type, commit with Tab.
        let is_combo = token.observed.role.eq_ignore_ascii_case("combo box");
        let wayland = crate::wayland::is_wayland();
        let background_route = !delivery.is_foreground()
            && !wayland
            && crate::input::real_pointer_input_available()
            && crate::input::real_keyboard_input_available();
        let foreground_route = delivery.is_foreground() && !wayland;
        if !background_route && !foreground_route {
            let detail = format!(
                "{ax_error}; the keyboard fallback needs {}",
                if wayland {
                    "an X11 session"
                } else {
                    "the focus-free real-input route (a writable /dev/uinput), or delivery_mode:\"foreground\""
                }
            );
            let refusal = Refusal::other(
                "set_value_unavailable",
                format!(
                    "set_value: element [{idx}] has no accessibility write route and no keyboard \
                     fallback is available: {detail}. Click the field, then use type_text."
                ),
                json!({"detail": detail, "effect": "none"}),
            );
            // Only X11 can run the foreground keyboard fallback.
            return Err(if wayland {
                refusal
            } else {
                refusal.with("escalation", json!({
                    "recommended": "foreground",
                    "reason": "click the field and type the value with delivery_mode:\"foreground\"",
                }))
            });
        }
        let value_for_keys = value.clone();
        let target = token.clone();
        let typed = spawn_blocking_bounded(
            "set_value keyboard fallback",
            foreground_budget(value.len()),
            move |req| -> anyhow::Result<(FallbackReport, u64)> {
                let (win, lx, ly) = resolve_element_local_coords(pid, &target, xid_opt)?;
                if is_combo {
                    return pick_from_popup(
                        req,
                        &cursor_id,
                        pid,
                        &target,
                        (win, lx, ly),
                        &value_for_keys,
                        foreground_route,
                    )
                    .map(|report| (report, win));
                }
                if foreground_route {
                    let (sx, sy) = window_local_to_screen(win, lx, ly)?;
                    crate::interaction::with_x11_foreground(
                        req,
                        win,
                        crate::input::ForegroundOptions::keyboard(),
                        crate::interaction::session_policy().menu,
                        |req| {
                            crate::input::send_click_xtest_desktop(
                                req,
                                sx.round() as i32,
                                sy.round() as i32,
                                1,
                                1,
                            )?;
                            crate::input::settle_client(win, CLICK_SETTLE);
                            crate::input::send_key_xtest(req, "a", &["ctrl"])?;
                            crate::input::send_type_text_xtest(req, &value_for_keys)?;
                            crate::input::send_key_xtest(req, "Tab", &[])
                        },
                    )?;
                    return Ok(((None, None), win));
                }
                let (_, guard) = crate::input::focus_guard::guarded(req, Some(pid), || {
                    x11_pixel_click_no_focus_steal(
                        req, &cursor_id, win, lx as i32, ly as i32, 1, 1,
                    )?;
                    crate::input::settle_client(win, CLICK_SETTLE);
                    background_virtual_key(req, &cursor_id, pid, win, "a", &["ctrl"])?;
                    background_virtual_text(
                        req,
                        &cursor_id,
                        pid,
                        win,
                        &value_for_keys,
                        crate::input::TypePacing::default(),
                    )?;
                    background_virtual_key(req, &cursor_id, pid, win, "Tab", &[])?;
                    Ok(())
                })?;
                Ok(((guard, None), win))
            },
        )
        .await;
        let path = match (is_combo, foreground_route) {
            (true, true) => "click_select_fg",
            (true, false) => "click_select_mpx",
            (false, true) => "click_type_fg",
            (false, false) => "click_type_mpx",
        };
        match typed.map_err(Refusal::task)? {
            Ok(((guard, warning), win)) => {
                let readback = spawn_blocking(move || {
                    crate::input::settle_client(win, COMMIT_SETTLE);
                    crate::atspi::read_value_token(&token)
                })
                .await
                .ok()
                .flatten();
                let outcome = set_value_outcome(idx, &value, path, delivery, readback);
                with_cleanup_warning(Ok(with_focus_guard(outcome, guard.as_ref())), warning)
            }
            Err(error) if crate::atspi::native::is_no_such_option(&error) => {
                Err(no_such_option(idx, &error))
            }
            Err(error) if error.is::<OptionPickSent>() => {
                let readback = read_back(token).await;
                let outcome = set_value_outcome(idx, &value, path, delivery, readback);
                Ok(pick_sent(outcome, &error))
            }
            Err(error) => Err(input_refusal(error)),
        }
    }
}

/// `set_value` named an option the combo box or list does not have.
fn no_such_option(idx: usize, error: &anyhow::Error) -> Refusal {
    let detail = error.to_string();
    let detail = detail
        .strip_prefix(crate::atspi::native::NO_SUCH_OPTION)
        .map_or(&*detail, |rest| rest.trim_start_matches(':').trim());
    Refusal::other(
        "option_not_found",
        format!(
            "set_value: element [{idx}] has {detail}; nothing was changed. Use an option's exact title \
             from get_window_state."
        ),
        json!({"detail": detail, "effect": "none"}),
    )
}

/// The focus guard's report and a warning about the fallback's cleanup.
type FallbackReport = (Option<crate::input::FocusGuardReport>, Option<String>);

/// The longest wait for the field to handle the click that focuses it, before
/// keys are sent to it.
const CLICK_SETTLE: std::time::Duration = std::time::Duration::from_millis(80);

/// The longest wait for the toolkit to commit a typed value on focus-out, or a
/// picked option as its popup closes, before the value is read back.
const COMMIT_SETTLE: std::time::Duration = std::time::Duration::from_millis(150);

/// How long `set_value` waits for an opened combo box popup to list its
/// options.
const POPUP_OPTIONS_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);
/// Pause between two reads of a popup whose AT-SPI signals cannot be watched.
const POPUP_POLL: std::time::Duration = std::time::Duration::from_millis(25);

/// Keyboard-fallback `set_value` on a combo box whose options cannot be
/// selected while it is closed: click it open (the real pointer: XTest in
/// the foreground, the session's MPX pointer in the background), activate
/// the option `value` names from the popup, and press Escape if the popup
/// is still open afterwards (an unknown option, or a toolkit that keeps it
/// open), so no popup is left behind. Returns the focus guard report and a
/// warning when the popup could not be closed after the pick.
fn pick_from_popup(
    req: crate::input::Request<'_>,
    cursor_id: &str,
    pid: u32,
    token: &crate::atspi::TokenElement,
    (win, lx, ly): (u64, f64, f64),
    value: &str,
    foreground: bool,
) -> anyhow::Result<FallbackReport> {
    let popup_open = || crate::atspi::options_showing_token(token);
    let close_popup = || -> anyhow::Result<()> {
        if !popup_open() {
            return Ok(());
        }
        if foreground {
            // Inside the click's transaction: the target still has the focus.
            crate::input::send_key_xtest(req, "Escape", &[])
        } else {
            background_virtual_key(req, cursor_id, pid, win, "Escape", &[]).map(|_| ())
        }
    };
    // Toolkits put the popup's rows in objects of their own, so any change in
    // the application is a reason to look again.
    let changes = token.object().ok().map(crate::atspi::Changes::of_app);
    let changes = std::cell::RefCell::new(changes);
    let pause = |left: std::time::Duration| match &mut *changes.borrow_mut() {
        Some(changes) => changes.pause(POPUP_POLL, left),
        None => std::thread::sleep(POPUP_POLL.min(left)),
    };
    let pick = || {
        pick_listed_option(value, POPUP_OPTIONS_WAIT, pause, || {
            crate::atspi::activate_option_token(token, value)
        })
    };
    let open_and_pick = || pick_then_close(pick, pause, popup_open, close_popup);
    if foreground {
        // Open, pick and close in one transaction, so the restore runs once
        // the popup is gone instead of closing it before the pick.
        let (sx, sy) = window_local_to_screen(win, lx, ly)?;
        let (warning, _report) = crate::interaction::with_x11_foreground(
            req,
            win,
            crate::input::ForegroundOptions::pointer(),
            crate::interaction::session_policy().menu,
            |req| {
                crate::input::send_click_xtest_desktop(
                    req,
                    sx.round() as i32,
                    sy.round() as i32,
                    1,
                    1,
                )?;
                open_and_pick()
            },
        )?;
        return Ok((None, warning));
    }
    let (warning, guard) = crate::input::focus_guard::guarded(req, Some(pid), || {
        x11_pixel_click_no_focus_steal(req, cursor_id, win, lx as i32, ly as i32, 1, 1)?;
        open_and_pick()
    })?;
    Ok((guard, warning))
}

/// Pick the option, then close the popup if it is still open. The pick's
/// error wins. A close that fails after a successful pick is a warning, not
/// an error: the option was set, and an error would invite picking again.
fn pick_then_close(
    pick: impl FnOnce() -> anyhow::Result<String>,
    pause: impl FnMut(std::time::Duration),
    popup_open: impl Fn() -> bool,
    close: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<Option<String>> {
    let picked = pick();
    // Let the toolkit close the popup on activation. `close` reads it again.
    cua_driver_core::pacing::await_until(COMMIT_SETTLE, pause, || (!popup_open()).then_some(()));
    let closed = close();
    picked?;
    Ok(closed.err().map(|error| {
        format!("closing the combo box popup after the pick failed ({error:#}), so it may still be open")
    }))
}

#[cfg(test)]
#[test]
fn a_failed_popup_close_never_turns_a_pick_into_an_error() {
    let closing_fails = || Err(anyhow::anyhow!("virtual keyboard unavailable"));
    let never = |_| panic!("a closed popup is not waited for");
    let warning = pick_then_close(|| Ok("Medium".into()), never, || false, closing_fails)
        .expect("the option was picked");
    assert!(
        warning.is_some_and(|warning| warning.contains("virtual keyboard unavailable")),
        "a failed close is reported beside the pick"
    );
    assert_eq!(
        pick_then_close(|| Ok("Medium".into()), never, || false, || Ok(())).unwrap(),
        None
    );
    let failed = pick_then_close(
        || Err(anyhow::anyhow!("no option named Huge")),
        never,
        || false,
        closing_fails,
    );
    assert_eq!(failed.unwrap_err().to_string(), "no option named Huge");
}

#[cfg(test)]
#[test]
fn a_pick_waits_for_its_popup_to_close_and_no_longer() {
    let reads = std::cell::Cell::new(0);
    let popup_open = || {
        reads.set(reads.get() + 1);
        reads.get() < 3
    };
    let pauses = std::cell::Cell::new(0);
    let notice = |_| pauses.set(pauses.get() + 1);
    pick_then_close(|| Ok("Medium".into()), notice, popup_open, || Ok(())).unwrap();
    assert_eq!((reads.get(), pauses.get()), (3, 2));

    let started = std::time::Instant::now();
    pick_then_close(
        || Ok("Medium".into()),
        std::thread::sleep,
        || true,
        || Ok(()),
    )
    .unwrap();
    assert!(started.elapsed() >= COMMIT_SETTLE);
}

/// Retry `activate` until the opened popup answers with its options or
/// `wait` runs out, with a `pause` between two tries that gets the time left
/// and ends early when the application changed. Then pick the option `value` names. A popup whose every
/// read answered and that still lists no options has no option `value`
/// names: the same `no_such_option` refusal as an unknown option. One whose
/// options could not be read stays an error, since a populated popup can be
/// unreadable too.
fn pick_listed_option(
    value: &str,
    wait: std::time::Duration,
    mut pause: impl FnMut(std::time::Duration),
    mut activate: impl FnMut() -> anyhow::Result<OptionPick>,
) -> anyhow::Result<String> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        let pick = activate()?;
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match pick {
            OptionPick::Picked { name } => return Ok(name),
            OptionPick::NoMatch { options } => {
                return Err(crate::atspi::no_such_option(value, &options))
            }
            OptionPick::NoOptions | OptionPick::Unavailable if !left.is_zero() => pause(left),
            OptionPick::NoOptions => return Err(crate::atspi::no_such_option(value, &[])),
            OptionPick::Unavailable => {
                anyhow::bail!("the combo box popup's options could not be read")
            }
        }
    }
}

async fn read_back(token: crate::atspi::TokenElement) -> Option<String> {
    spawn_blocking(move || crate::atspi::read_value_token(&token))
        .await
        .ok()
        .flatten()
}

/// A combo box pick that was sent but not answered ([`OptionPickSent`]): the
/// option may be set, so it is reported like a write with its readback, never
/// as a failure that invites picking again. Without a matching readback the
/// effect is unknown, not a no-op, and no escalation is offered.
fn pick_sent(mut outcome: DeliveryOutcome, error: &anyhow::Error) -> DeliveryOutcome {
    if outcome.record.effect != ActionEffect::Confirmed {
        outcome.record.effect = ActionEffect::Unverifiable;
        outcome.record.escalation = None;
    }
    outcome.summary.push_str(&format!(
        " Note: the option pick was sent, but {error}; it may have taken effect. Read it back \
         before picking again."
    ));
    outcome
}

/// What a write did: confirmed only when the element read back the requested
/// value.
fn set_value_outcome(
    idx: usize,
    value: &str,
    path: &str,
    delivery: DeliveryMode,
    readback: Option<String>,
) -> DeliveryOutcome {
    let transport = match path {
        "ax" => ActionTransport::LinuxAtSpiValue,
        "click_select_fg" | "click_type_fg" => ActionTransport::LinuxXTest,
        _ => ActionTransport::LinuxX11MpxUinput,
    };
    let sent = |readback: &str| {
        let summary = format!("Set [{idx}] to '{value}' (path={path}). {readback}");
        DeliveryOutcome::sent(transport, delivery, summary)
    };
    let Some(seen) = readback else {
        return sent("Unconfirmed. Check get_window_state.");
    };
    let read = if path_normalised_to_basename(value, &seen) {
        format!("File chooser changed directory and kept '{seen}' (committed).")
    } else if seen == value {
        "Readback matched.".to_owned()
    } else if values_agree(value, &seen) {
        format!("Read back '{seen}'.")
    } else {
        let (kind, reason) = non_ax_escalation();
        return sent(&format!(
            "Read back '{seen}'. Commit uncertain. Check get_window_state."
        ))
        .effect(ActionEffect::SuspectedNoop)
        .escalate(kind, reason);
    };
    sent(&read).verified(EvidenceKind::AccessibilityReadback, "")
}

/// A Qt/GTK file chooser given an absolute path in its "File name" field
/// moves to that directory and shows only the final component: the readback
/// is the basename, and the write committed.
fn path_normalised_to_basename(value: &str, seen: &str) -> bool {
    let value = value.trim();
    let seen = seen.trim();
    value.contains('/')
        && !seen.is_empty()
        && value
            .rsplit('/')
            .next()
            .is_some_and(|base| !base.is_empty() && base == seen)
}

#[cfg(test)]
mod set_value_tests {
    use super::*;

    fn outcome(value: &str, path: &str, readback: Option<&str>) -> DeliveryOutcome {
        let background = DeliveryMode::BackgroundPreferred;
        set_value_outcome(3, value, path, background, readback.map(str::to_owned))
    }

    fn effect_of(value: &str, path: &str, readback: Option<&str>) -> ActionEffect {
        outcome(value, path, readback).record.effect
    }

    #[test]
    fn a_file_chooser_keeping_the_basename_counts_as_committed() {
        assert!(path_normalised_to_basename(
            "/home/user/Desktop/tone.wav",
            "tone.wav"
        ));
        assert!(!path_normalised_to_basename(
            "/home/user/Desktop/tone.wav",
            "other.wav"
        ));
        assert!(!path_normalised_to_basename("tone.wav", "tone.wav"));
        let value = "/home/user/Desktop/tone.wav";
        let committed = effect_of(value, "ax", Some("tone.wav"));
        assert_eq!(committed, ActionEffect::Confirmed);
    }

    #[test]
    fn readback_agreement_is_numeric_aware() {
        assert!(values_agree("40", "40.0"));
        assert!(values_agree("40", " 40 "));
        assert!(values_agree("abc", "abc"));
        assert!(!values_agree("40", "41"));
        assert!(!values_agree("40", "forty"));
    }

    #[test]
    fn a_write_is_confirmed_only_by_a_matching_readback() {
        let confirmed = effect_of("40", "click_type_mpx", Some("40.0"));
        assert_eq!(confirmed, ActionEffect::Confirmed);
        let noop = outcome("40", "ax", Some("10.0"));
        assert_eq!(noop.record.effect, ActionEffect::SuspectedNoop);
        assert!(noop.record.escalation.is_some());
        assert!(noop.summary.contains("Read back '10.0'"));
        assert_eq!(effect_of("40", "ax", None), ActionEffect::Unverifiable);
    }

    #[test]
    fn a_combo_box_listing_no_options_refuses_the_value_and_changes_nothing() {
        let mut attempts = 0;
        let error = pick_listed_option(
            "Blue",
            std::time::Duration::ZERO,
            std::thread::sleep,
            || {
                attempts += 1;
                Ok(OptionPick::NoOptions)
            },
        )
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert!(crate::atspi::native::is_no_such_option(&error), "{error}");
        let refused = no_such_option(3, &error);
        let s = refused.fields();
        assert_eq!(s["code"], "option_not_found");
        assert_eq!(s["effect"], "none");
        assert_eq!(s["detail"], "no option \"Blue\"; it lists no options");
    }

    #[test]
    fn an_unreadable_popup_is_never_reported_as_having_no_such_option() {
        let error = pick_listed_option(
            "Blue",
            std::time::Duration::ZERO,
            std::thread::sleep,
            || Ok(OptionPick::Unavailable),
        )
        .unwrap_err();
        assert!(!crate::atspi::native::is_no_such_option(&error), "{error}");
    }

    #[test]
    fn a_popup_that_lists_its_options_late_still_gets_the_pick() {
        let mut attempts = 0;
        let mut offered = Vec::new();
        let limit = std::time::Duration::from_secs(5);
        let notice = |left| offered.push(left);
        let picked = pick_listed_option("Blue", limit, notice, || {
            attempts += 1;
            Ok(match attempts {
                1 => OptionPick::Unavailable,
                2 => OptionPick::NoOptions,
                _ => OptionPick::Picked {
                    name: "Blue".to_owned(),
                },
            })
        })
        .unwrap();
        assert_eq!(picked, "Blue");
        assert_eq!(attempts, 3);
        // Every notice led to one read, and each pause could use all the time.
        assert_eq!(offered.len(), 2);
        assert!(offered[1] <= offered[0] && offered[0] <= limit);
    }

    #[test]
    fn a_sent_pick_is_never_reported_as_failed_or_a_noop() {
        let sent = anyhow::Error::new(OptionPickSent("the option's action did not answer".into()));
        // The combo box already shows the option: the pick landed.
        let landed = pick_sent(outcome("Medium", "ax", Some("Medium")), &sent);
        assert_eq!(landed.record.effect, ActionEffect::Confirmed);
        // It shows the old option, or nothing: unknown, with no escalation
        // that would send the pick again.
        for readback in [Some("Small"), None] {
            let unknown = pick_sent(outcome("Medium", "click_select_mpx", readback), &sent);
            assert_eq!(unknown.record.effect, ActionEffect::Unverifiable);
            assert!(unknown.record.escalation.is_none());
            assert!(unknown.summary.contains("may have taken effect"));
        }
    }
}

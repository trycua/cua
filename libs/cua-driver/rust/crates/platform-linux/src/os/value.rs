// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::{
    backend::Native,
    budget::foreground_budget,
    cursor,
    element::{
        prove_token_element, refuse_if_disabled, resolve_element_local_coords,
        window_local_to_screen,
    },
    reach::admit_keys,
    refuse::{atspi_write, cautioned, element_refusal, input_refusal},
    sent::{
        background_virtual_key, background_virtual_text, with_focus_guard,
        x11_pixel_click_no_focus_steal,
    },
};
use crate::{
    atspi::{
        native::{is_no_such_option, is_no_value_route, OptionPick, OptionPickSent},
        TokenElement,
    },
    input::{
        action::spawn_blocking_bounded, focus_guard::guarded, ForegroundOptions, Request,
        TypePacing,
    },
    interaction::{session_policy, with_x11_foreground},
    wayland::is_wayland,
};
use anyhow::Error;
use cua_driver_core::{
    action_record::{ActionEffect, ActionTransport, EvidenceKind},
    desktop_state::spawn_blocking,
    os_backend::{
        non_ax_escalation, BadArgument, Caution, DeliveryOutcome, FocusGuardReport, Input,
        InputFault, Note, Refusal,
    },
    typed_text::values_agree,
};
use std::time::Duration;

/// Write the value of the element the token names, and say what it reads back.
pub(super) async fn write(
    os: &Native,
    input: Input<Native, String>,
) -> Result<DeliveryOutcome, Refusal> {
    let (call, pid, value) = (input.call, input.pid, input.action);
    let xid = input.window_id.unwrap_or_default();
    let delivery = call.delivery;
    admit_keys(pid, xid).await?;
    let token = prove_token_element(pid, &input.element, "set_value").await?;
    refuse_if_disabled(pid, input.window_id, token.as_ref(), "set_value").await?;
    let Some(token) = token else {
        let tool = "set_value";
        return Err(BadArgument::ElementRequired { tool }.into());
    };
    let index = token.index;
    let shown = Some(token.clone());
    cursor::reveal_keyboard(&os.state, &call, pid, xid, shown, None, true).await;

    // 1. Focus-free accessibility write on the exact snapshot object.
    let (target, wanted) = (token.clone(), value.clone());
    let write = move |_: Request<'_>| crate::atspi::write_token_value(&target, &wanted);
    let budget = foreground_budget(0);
    let (written, guard) = atspi_write("set_value", budget, delivery, pid, xid, write).await?;
    let sent = DeliveryOutcome::sent(ActionTransport::LinuxAtSpiValue, delivery);
    let no_route = match written {
        Ok(option) => {
            let value = option.as_deref().unwrap_or(&value);
            let outcome = judged(sent, value, read_back(token).await);
            return Ok(with_focus_guard(outcome, guard.as_ref()));
        }
        Err(error) if error.is::<OptionPickSent>() => {
            let outcome = judged(sent, &value, read_back(token).await);
            return Ok(pick_sent(outcome, &error));
        }
        Err(error) if is_no_such_option(&error) => {
            return Err(no_such_option(index, &value, &error))
        }
        Err(error)
            if is_no_value_route(&error)
                || error.is::<crate::atspi::native::QtLineEditSetsText>() =>
        {
            error
        }
        Err(error) => return Err(element_refusal("set_value", Some(index), error)),
    };

    // 2. No accessibility write route. A combo box is opened with a click
    //    and the option picked from its popup (whose items only exist and
    //    act while it is open), then the popup is closed. Anything else is
    //    typed like a user would: click the field (real pointer), select
    //    all, type, commit with Tab.
    let foreground = delivery.is_foreground();
    let real_input = foreground
        || (crate::input::real_pointer_input_available()
            && crate::input::real_keyboard_input_available());
    if is_wayland() || !real_input {
        return Err(no_write_route(index, &no_route));
    }
    let keys = Keys {
        cursor_id: cursor::key(&call),
        pid,
        xid,
        token: token.clone(),
        value: value.clone(),
        foreground,
    };
    let combo = token.observed.role.eq_ignore_ascii_case("combo box");
    let budget = foreground_budget(value.len());
    let entered = spawn_blocking_bounded("set_value keyboard fallback", budget, move |req| {
        if combo {
            keys.pick(req)
        } else {
            keys.type_over(req).map(|guard| (guard, None))
        }
    });
    let transport = if foreground {
        ActionTransport::LinuxXTest
    } else {
        ActionTransport::LinuxX11MpxUinput
    };
    let sent = DeliveryOutcome::sent(transport, delivery);
    let sent = sent.noted((!combo).then_some(Note::EnteredByKeys));
    match entered.await.map_err(Refusal::task)? {
        Ok((guard, warning)) => {
            let read = spawn_blocking(move || {
                crate::input::settle_client(xid, COMMIT_SETTLE);
                crate::atspi::read_value_token(&token)
            });
            let outcome = judged(sent, &value, read.await.ok().flatten());
            let outcome = with_focus_guard(outcome, guard.as_ref());
            cautioned(Ok(outcome), warning.map(Caution::Cleanup))
        }
        Err(error) if is_no_such_option(&error) => Err(no_such_option(index, &value, &error)),
        Err(error) if error.is::<OptionPickSent>() => {
            let outcome = judged(sent, &value, read_back(token).await);
            Ok(pick_sent(outcome, &error))
        }
        Err(error) => Err(input_refusal(error)),
    }
}

fn no_write_route(index: usize, error: &Error) -> Refusal {
    let needs = if is_wayland() {
        "an X11 session"
    } else {
        "the focus-free real-input route (a writable /dev/uinput), or delivery_mode:\"foreground\""
    };
    let detail = format!("{error}; the keyboard fallback needs {needs}");
    InputFault::NoWriteRoute { index, detail }.into()
}

/// `set_value` named an option the combo box or list does not have.
fn no_such_option(index: usize, value: &str, error: &Error) -> Refusal {
    let detail = error.to_string();
    let detail = detail
        .strip_prefix(crate::atspi::native::NO_SUCH_OPTION)
        .map_or(&*detail, |rest| rest.trim_start_matches(':').trim());
    InputFault::OptionNotFound {
        index,
        value: value.to_owned(),
        options: Vec::new(),
        detail: Some(detail.to_owned()),
    }
    .into()
}

/// A value entered with a click and keys on X11.
struct Keys {
    cursor_id: String,
    pid: u32,
    xid: u64,
    token: TokenElement,
    value: String,
    foreground: bool,
}

impl Keys {
    fn place(&self) -> anyhow::Result<(u64, f64, f64)> {
        resolve_element_local_coords(self.pid, &self.token, Some(self.xid))
    }

    fn pick(&self, req: Request<'_>) -> anyhow::Result<FallbackReport> {
        let place = self.place()?;
        let (cursor_id, value) = (&self.cursor_id, &self.value);
        pick_from_popup(
            req,
            cursor_id,
            self.pid,
            &self.token,
            place,
            value,
            self.foreground,
        )
    }

    fn type_over(&self, req: Request<'_>) -> anyhow::Result<Option<FocusGuardReport>> {
        use crate::input::{send_click_xtest_desktop, send_key_xtest, send_type_text_xtest};
        let (win, x, y) = self.place()?;
        let (cursor_id, pid) = (&self.cursor_id, self.pid);
        if self.foreground {
            let (x, y) = window_local_to_screen(win, x, y)?;
            let (x, y) = (x.round() as i32, y.round() as i32);
            let (opts, mode) = (ForegroundOptions::keyboard(), session_policy().menu);
            with_x11_foreground(req, win, opts, mode, |req| {
                send_click_xtest_desktop(req, x, y, 1, 1)?;
                crate::input::settle_client(win, CLICK_SETTLE);
                send_key_xtest(req, "a", &["ctrl"])?;
                send_type_text_xtest(req, &self.value)?;
                send_key_xtest(req, "Tab", &[])
            })?;
            return Ok(None);
        }
        let ((), guard) = guarded(req, Some(pid), || {
            let pacing = TypePacing::default();
            x11_pixel_click_no_focus_steal(req, cursor_id, win, (x as i32, y as i32), 1, 1)?;
            crate::input::settle_client(win, CLICK_SETTLE);
            background_virtual_key(req, cursor_id, pid, win, "a", &["ctrl"])?;
            background_virtual_text(req, cursor_id, pid, win, &self.value, pacing)?;
            background_virtual_key(req, cursor_id, pid, win, "Tab", &[])?;
            Ok(())
        })?;
        Ok(guard)
    }
}

/// The focus guard's report and a warning about the fallback's cleanup.
type FallbackReport = (Option<FocusGuardReport>, Option<String>);

/// The longest wait for the field to handle the click that focuses it, before
/// keys are sent to it.
const CLICK_SETTLE: Duration = Duration::from_millis(80);

/// The longest wait for the toolkit to commit a typed value on focus-out, or a
/// picked option as its popup closes, before the value is read back.
const COMMIT_SETTLE: Duration = Duration::from_millis(150);

/// How long `set_value` waits for an opened combo box popup to list its
/// options.
const POPUP_OPTIONS_WAIT: Duration = Duration::from_millis(1500);
/// Pause between two reads of a popup whose AT-SPI signals cannot be watched.
const POPUP_POLL: Duration = Duration::from_millis(25);

/// Keyboard-fallback `set_value` on a combo box whose options cannot be
/// selected while it is closed: click it open (the real pointer: XTest in
/// the foreground, the session's MPX pointer in the background), activate
/// the option `value` names from the popup, and press Escape if the popup
/// is still open afterwards (an unknown option, or a toolkit that keeps it
/// open), so no popup is left behind. Returns the focus guard report and a
/// warning when the popup could not be closed after the pick.
fn pick_from_popup(
    req: Request<'_>,
    cursor_id: &str,
    pid: u32,
    token: &TokenElement,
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
    let pause = |left: Duration| match &mut *changes.borrow_mut() {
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
        let (warning, _report) = with_x11_foreground(
            req,
            win,
            ForegroundOptions::pointer(),
            session_policy().menu,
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
    let (warning, guard) = guarded(req, Some(pid), || {
        let at = (lx as i32, ly as i32);
        x11_pixel_click_no_focus_steal(req, cursor_id, win, at, 1, 1)?;
        open_and_pick()
    })?;
    Ok((guard, warning))
}

/// Pick the option, then close the popup if it is still open. The pick's
/// error wins. A close that fails after a successful pick is a warning, not
/// an error: the option was set, and an error would invite picking again.
fn pick_then_close(
    pick: impl FnOnce() -> anyhow::Result<String>,
    pause: impl FnMut(Duration),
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
    wait: Duration,
    mut pause: impl FnMut(Duration),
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

async fn read_back(token: TokenElement) -> Option<String> {
    spawn_blocking(move || crate::atspi::read_value_token(&token))
        .await
        .ok()
        .flatten()
}

/// A combo box pick that was sent but not answered ([`OptionPickSent`]): the
/// option may be set, so it is reported like a write with its readback, never
/// as a failure that invites picking again. Without a matching readback the
/// effect is unknown, not a no-op, and no escalation is offered.
fn pick_sent(mut outcome: DeliveryOutcome, error: &Error) -> DeliveryOutcome {
    if outcome.record.effect != ActionEffect::Confirmed {
        outcome.record.effect = ActionEffect::Unverifiable;
        outcome.record.escalation = None;
    }
    let detail = format!("the option pick was sent, but {error}");
    outcome.detail(detail).note(Note::StillRunning)
}

/// What a write did: confirmed only when the element read back the requested
/// value.
fn judged(sent: DeliveryOutcome, value: &str, readback: Option<String>) -> DeliveryOutcome {
    let Some(seen) = readback else {
        return sent;
    };
    let landed = path_normalised_to_basename(value, &seen) || values_agree(value, &seen);
    let sent = if landed {
        sent.verified(EvidenceKind::AccessibilityReadback, "")
    } else {
        let (kind, reason) = non_ax_escalation(is_wayland());
        sent.effect(ActionEffect::SuspectedNoop)
            .escalate(kind, reason)
    };
    let differs = seen != value;
    sent.noted(differs.then_some(Note::ReadsBack(seen)))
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
    use cua_driver_core::action_record::ActualDelivery;

    fn outcome(value: &str, readback: Option<&str>) -> DeliveryOutcome {
        let mode = ActualDelivery::Background;
        let sent = DeliveryOutcome::sent(ActionTransport::LinuxAtSpiValue, mode);
        judged(sent, value, readback.map(str::to_owned))
    }

    fn effect_of(value: &str, readback: Option<&str>) -> ActionEffect {
        outcome(value, readback).record.effect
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
        let committed = effect_of(value, Some("tone.wav"));
        assert_eq!(committed, ActionEffect::Confirmed);
    }

    #[test]
    fn a_write_is_confirmed_only_by_a_matching_readback() {
        let confirmed = effect_of("40", Some("40.0"));
        assert_eq!(confirmed, ActionEffect::Confirmed);
        let noop = outcome("40", Some("10.0"));
        assert_eq!(noop.record.effect, ActionEffect::SuspectedNoop);
        assert!(noop.record.escalation.is_some());
        assert_eq!(noop.notes, [Note::ReadsBack("10.0".into())]);
        assert_eq!(effect_of("40", None), ActionEffect::Unverifiable);
    }

    #[test]
    fn a_combo_box_listing_no_options_refuses_the_value_and_changes_nothing() {
        let mut attempts = 0;
        let error = pick_listed_option("Blue", Duration::ZERO, std::thread::sleep, || {
            attempts += 1;
            Ok(OptionPick::NoOptions)
        })
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert!(crate::atspi::native::is_no_such_option(&error), "{error}");
        let refused = no_such_option(3, "Blue", &error);
        let Some(InputFault::OptionNotFound { detail, .. }) = refused.fault() else {
            panic!("{refused:?}");
        };
        let detail = detail.as_deref();
        assert_eq!(detail, Some("no option \"Blue\"; it lists no options"));
    }

    #[test]
    fn an_unreadable_popup_is_never_reported_as_having_no_such_option() {
        let error = pick_listed_option("Blue", Duration::ZERO, std::thread::sleep, || {
            Ok(OptionPick::Unavailable)
        })
        .unwrap_err();
        assert!(!crate::atspi::native::is_no_such_option(&error), "{error}");
    }

    #[test]
    fn a_popup_that_lists_its_options_late_still_gets_the_pick() {
        let mut attempts = 0;
        let mut offered = Vec::new();
        let limit = Duration::from_secs(5);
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
        let landed = pick_sent(outcome("Medium", Some("Medium")), &sent);
        assert_eq!(landed.record.effect, ActionEffect::Confirmed);
        // It shows the old option, or nothing: unknown, with no escalation
        // that would send the pick again.
        for readback in [Some("Small"), None] {
            let unknown = pick_sent(outcome("Medium", readback), &sent);
            assert_eq!(unknown.record.effect, ActionEffect::Unverifiable);
            assert!(unknown.record.escalation.is_none());
            assert!(unknown.notes.contains(&Note::StillRunning));
        }
    }
}

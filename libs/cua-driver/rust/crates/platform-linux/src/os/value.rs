// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The native steps of `set_value`: the AT-SPI write, a pick from the popup of
//! a combo box, and the keys of a field that takes nothing else.

use super::{
    budget::foreground_budget,
    cursor,
    element::{
        element_local_center, prove_token_element, refuse_if_disabled, rounded,
        window_local_to_screen,
    },
    reach::admit_keys,
    refuse::{atspi_write, cautioned, element_refusal, input_refusal, invalid, worked},
    sent::{background_click, typed, Keystrokes},
    Native,
};
use crate::{
    atspi::{
        native::{
            is_no_such_option, is_no_value_route, OptionPick, OptionPickSent, QtLineEditSetsText,
        },
        Changes, TokenElement,
    },
    input::{
        action::{spawn_blocking_bounded, Action},
        delivery::DeliveryMode,
        focus_guard::guarded,
        focus_report::{with_focus_guard, FocusGuardReport},
        send_click_xtest_desktop, settle_client, ForegroundOptions, Request, TypePacing,
    },
    interaction::{session_policy, ForegroundGuard, Front},
    wayland::{agent_seat, click_focused, is_wayland, window_local_to_output},
};
use anyhow::Error;
use cua_driver_core::os::{act, Sent};
use cua_driver_core::{
    action_record::{ActionTransport, EvidenceKind},
    desktop_state::{spawn_blocking, Window},
    os::{
        notes, Aimed, Committed, DeliveryOutcome, Held, Input, Refusal, RefusalCode, Signal,
        Written,
    },
    typed_text::values_agree,
};
use std::{sync::Arc, time::Duration};

pub(crate) struct Aim {
    window: Window,
    token: TokenElement,
}

type Act = Aimed<Native, String, Aim>;

impl Native {
    pub(super) async fn send_value(&self, input: Input<Self, String>) -> Sent {
        let mut act = Aimed::prepare(self, input, Self::value_aim, Self::value_show).await?;
        let written = self.control_set_value(&mut act).await?;
        let (act, sent) = act
            .confirm(self, written, Self::control_read_value, Self::watch_value)
            .await?;
        let Some(sent) = sent else {
            return act
                .deliver(
                    self,
                    Self::value_front,
                    Self::type_behind,
                    |os, guard, act| os.retype(&Held::Front(guard), act),
                )
                .await;
        };
        Ok(sent)
    }
    fn retype(
        &self,
        held: &Held<'_, crate::interaction::ForegroundGuard, KeyHold>,
        act: &Act,
    ) -> Sent {
        self.control_focus(held, act)?;
        act::Edit {
            read: &|| self.control_read_value(act),
            watch: &|| self.watch_value(act),
            ready: &|| true,
            select: &|| self.select_value(held, act),
            send: &|text| self.send_text_chunk(held, act, text),
            delete: &|| self.delete_selection(held, act),
            commit: &|| self.commit_value(held, act),
        }
        .retype(&act.input.action, self.typed_by(held), held.mode(), || None)
    }

    async fn value_aim(&self, input: &Input<Self, String>) -> Result<Aim, Refusal> {
        let (pid, xid) = (input.pid, input.window_id.unwrap_or_default());
        admit_keys(pid, xid).await?;
        let token = prove_token_element(pid, &input.element).await?;
        refuse_if_disabled(pid, input.window_id, token.as_ref()).await?;
        Ok(Aim {
            window: Window { pid, id: xid },
            token: token.ok_or_else(|| invalid("set_value needs an element_token"))?,
        })
    }

    async fn value_show(&self, act: &Act) {
        let (call, Window { pid, id: xid }) = (&act.input.call, act.aim.window);
        let token = Some(act.aim.token.clone());
        cursor::reveal_keyboard(&self.state, call, pid, xid, token, None, true).await;
    }

    fn value_front(&self, act: &Act) -> Option<Front> {
        let budget = foreground_budget(act.input.action.len());
        let (options, mode) = (ForegroundOptions::keyboard(), session_policy().menu);
        Some(Front::new(act.aim.window, options, mode, budget))
    }
}

/// The agent's own keyboard, on a window that stays behind.
pub(crate) struct KeyHold {
    action: Option<Arc<Action>>,
    cursor_id: String,
}

impl KeyHold {
    fn request(&self) -> Request<'_> {
        Request {
            action: self.action.as_ref(),
            ..Request::default()
        }
    }
}

/// Ends a wait when the field says that something in it changed.
struct ValueSignal(Option<Changes>);

impl ValueSignal {
    fn wait(&mut self, limit: Duration) {
        match &mut self.0 {
            Some(changes) => changes.pause(READ_GAP, limit),
            None => std::thread::sleep(READ_GAP.min(limit)),
        }
    }
}

fn strike(
    held: &Held<'_, crate::interaction::ForegroundGuard, KeyHold>,
    act: &Act,
    keys: Keystrokes<'_>,
) -> Result<(), Refusal> {
    match (held, keys) {
        (Held::Front(front), keys) => front
            .run(|req| strike_focused(req, keys))
            .map_err(input_refusal),
        (Held::Behind(hold), keys) => {
            let sent = keys.to_window_behind(hold.request(), &hold.cursor_id, act.aim.window);
            let report = sent.map_err(input_refusal)?;
            let chars = match keys {
                Keystrokes::Text(text, _) => text.chars().count(),
                Keystrokes::Chord(..) => 1,
            };
            typed(&report, None, chars).map(drop)
        }
    }
}

/// Keys to the window in front: XTest on X11, and the focused surface's own
/// input on Wayland, where XTest reaches no native client.
fn strike_focused(req: Request<'_>, keys: Keystrokes<'_>) -> anyhow::Result<()> {
    if !is_wayland() {
        return keys.by_xtest(req);
    }
    match keys {
        Keystrokes::Chord(key, []) => crate::wayland::press_key_focused(req, key).map(drop),
        Keystrokes::Chord(key, modifiers) => {
            let mut chord: Vec<String> = modifiers.iter().map(|m| (*m).to_owned()).collect();
            chord.push(key.to_owned());
            crate::wayland::hotkey_focused(req, &chord).map(drop)
        }
        Keystrokes::Text(text, pacing) if pacing.is_batched() => {
            crate::wayland::type_text_focused(req, text).map(drop)
        }
        Keystrokes::Text(text, pacing) => crate::wayland::type_text_focused_paced(
            req,
            text,
            Duration::from_millis(pacing.delay_ms),
        )
        .map(drop),
    }
}

/// Whether `set_value` may click the field and type over it, with no
/// accessibility write. On Wayland only foreground delivery can, and only
/// while the session's foreground input is available.
pub(crate) fn may_type_for(wayland: bool, foreground: bool, input_available: bool) -> bool {
    if wayland {
        return foreground && input_available;
    }
    foreground || input_available
}

fn may_type(delivery: DeliveryMode) -> bool {
    let wayland = is_wayland();
    let real_input = if wayland {
        agent_seat::foreground_input_available()
    } else {
        crate::input::real_pointer_input_available()
            && crate::input::real_keyboard_input_available()
    };
    may_type_for(wayland, delivery.is_foreground(), real_input)
}

impl Native {
    /// A focus-free accessibility write on the exact snapshot object, or, for
    /// a combo box, an option picked from its popup.
    async fn control_set_value(&self, act: &mut Act) -> Result<Written, Refusal> {
        let (delivery, value) = (act.input.call.delivery, &act.input.action);
        let (window, token) = (act.aim.window, &act.aim.token);
        let Window { pid, id: xid } = window;
        let (target, wanted) = (token.clone(), value.clone());
        let write = move |_: Request<'_>| crate::atspi::write_token_value(&target, &wanted);
        let budget = foreground_budget(0);
        let (written, guard) = atspi_write("set_value", budget, delivery, pid, xid, write).await?;
        let sent = DeliveryOutcome::sent(ActionTransport::LinuxAtSpiValue, delivery);
        let no_route = match written {
            Ok(None) => return Ok(Written::Accepted(with_focus_guard(sent, guard.as_ref()))),
            Ok(Some(option)) => {
                let sent = with_focus_guard(sent, guard.as_ref());
                return Ok(Written::Done(picked(sent, &option, token).await));
            }
            Err(error) if is_no_value_route(&error) || error.is::<QtLineEditSetsText>() => error,
            Err(error) => return failed_pick(sent, value, token, error).await,
        };

        // Without a write route the field is clicked and typed over like a
        // user would: through the focused surface on Wayland, and through
        // XTest on X11.
        let foreground = delivery.is_foreground();
        if !may_type(delivery) {
            return Err(no_write_route(&no_route));
        }
        if !token.observed.role.eq_ignore_ascii_case("combo box") {
            return Ok(Written::NeedsTyping);
        }
        let (cursor_id, budget) = (cursor::key(&act.input.call), foreground_budget(value.len()));
        let (target, option) = (token.clone(), value.clone());
        let entered = spawn_blocking_bounded("set_value popup", budget, move |req| {
            let hold = KeyHold {
                action: req.action.cloned(),
                cursor_id,
            };
            pick_from_popup(&hold, window, &target, &option, foreground)
        });
        let sent = DeliveryOutcome::sent(typed_by(foreground), delivery);
        match entered.await.map_err(Refusal::task)? {
            Ok((guard, warning)) => {
                let sent = with_focus_guard(sent, guard.as_ref());
                let sent = picked(sent, value, token).await;
                cautioned(Ok(sent), warning).map(Written::Done)
            }
            Err(error) => failed_pick(sent, value, token, error).await,
        }
    }

    /// Whatever the keys open may take the focus: guard and restore.
    async fn type_behind(&self, act: Act) -> Sent {
        let os = self.clone();
        let (pid, cursor_id) = (act.input.pid, cursor::key(&act.input.call));
        let budget = foreground_budget(act.input.action.len());
        let typed = spawn_blocking_bounded("set_value keys", budget, move |req| {
            let hold = KeyHold {
                action: req.action.cloned(),
                cursor_id,
            };
            guarded(req, Some(pid), || Ok(os.retype(&Held::Behind(&hold), &act)))
        });
        let (sent, guard) = worked(typed.await)?;
        sent.map(|sent| with_focus_guard(sent, guard.as_ref()))
    }

    fn typed_by(
        &self,
        held: &Held<'_, crate::interaction::ForegroundGuard, KeyHold>,
    ) -> ActionTransport {
        typed_by(matches!(held, Held::Front(_)))
    }

    /// Click into the field.
    fn control_focus(
        &self,
        held: &Held<'_, crate::interaction::ForegroundGuard, KeyHold>,
        act: &Act,
    ) -> Result<(), Refusal> {
        let Aim { window, token } = &act.aim;
        let xid = window.id;
        let at = element_local_center(window.pid, token, xid).map_err(input_refusal)?;
        let clicked = match held {
            Held::Front(front) => front.run(|req| {
                if is_wayland() {
                    let (x, y) = rounded(at);
                    let output = window_local_to_output(xid, x, y)?;
                    return click_focused(req, output, 1, 1);
                }
                let (x, y) = rounded(window_local_to_screen(xid, at.0, at.1)?);
                send_click_xtest_desktop(req, x, y, 1, 1)
            }),
            Held::Behind(hold) => {
                let at = (at.0 as i32, at.1 as i32);
                background_click(hold.request(), &hold.cursor_id, xid, at, 1, 1).map(drop)
            }
        };
        clicked.map_err(input_refusal)?;
        settle_client(xid, CLICK_SETTLE);
        Ok(())
    }

    fn control_read_value(&self, act: &Act) -> Option<String> {
        let shown = crate::atspi::read_value_token(&act.aim.token)?;
        let value = &act.input.action;
        let same = path_normalised_to_basename(value, &shown);
        Some(if same { value.clone() } else { shown })
    }

    fn watch_value(&self, act: &Act) -> Signal {
        let mut signal = ValueSignal(act.aim.token.object().ok().map(Changes::of));
        Box::new(move |limit| signal.wait(limit))
    }

    fn select_value(
        &self,
        held: &Held<'_, crate::interaction::ForegroundGuard, KeyHold>,
        act: &Act,
    ) -> Result<(), Refusal> {
        strike(held, act, Keystrokes::Chord("a", &["ctrl"]))
    }

    fn send_text_chunk(
        &self,
        held: &Held<'_, crate::interaction::ForegroundGuard, KeyHold>,
        act: &Act,
        text: &str,
    ) -> Result<(), Refusal> {
        strike(held, act, Keystrokes::Text(text, TypePacing::default()))
    }

    fn delete_selection(
        &self,
        held: &Held<'_, crate::interaction::ForegroundGuard, KeyHold>,
        act: &Act,
    ) -> Result<(), Refusal> {
        strike(held, act, Keystrokes::Chord("Delete", &[]))
    }

    /// Toolkits commit a typed value as the focus leaves the field.
    fn commit_value(
        &self,
        held: &Held<'_, crate::interaction::ForegroundGuard, KeyHold>,
        act: &Act,
    ) -> Result<Committed, Refusal> {
        strike(held, act, Keystrokes::Chord("Tab", &[]))?;
        settle_client(act.aim.window.id, COMMIT_SETTLE);
        Ok(Committed::default())
    }
}

fn typed_by(foreground: bool) -> ActionTransport {
    if foreground {
        ActionTransport::LinuxXTest
    } else {
        ActionTransport::LinuxX11MpxUinput
    }
}

fn no_write_route(error: &Error) -> Refusal {
    let needs = if is_wayland() {
        "typing it needs delivery_mode:\"foreground\" and foreground input on this Wayland session"
    } else {
        "typing it needs a writable /dev/uinput, or delivery_mode:\"foreground\""
    };
    Refusal::new(
        RefusalCode::SetValueUnavailable,
        format!("{error}; {needs}"),
    )
}

/// What the control shows after an option was picked. Its name is the value,
/// so a readback of anything else leaves the pick open.
async fn picked(sent: DeliveryOutcome, option: &str, token: &TokenElement) -> DeliveryOutcome {
    let token = token.clone();
    let read = spawn_blocking(move || crate::atspi::read_value_token(&token)).await;
    judged(sent, option, read.ok().flatten())
}

fn judged(sent: DeliveryOutcome, option: &str, shown: Option<String>) -> DeliveryOutcome {
    match shown {
        Some(shown) if values_agree(option, &shown) => {
            sent.verified(EvidenceKind::AccessibilityReadback, "it shows the option")
        }
        shown => sent.noted(shown.map(|shown| notes::reads_back(&shown))),
    }
}

/// A pick that was sent but not answered ([`OptionPickSent`]) may have set the
/// option: it is reported with its readback, never as a failure that invites
/// picking again.
async fn failed_pick(
    sent: DeliveryOutcome,
    value: &str,
    token: &TokenElement,
    error: Error,
) -> Result<Written, Refusal> {
    if error.is::<OptionPickSent>() {
        let sent = sent.detail(format!("the option pick was sent, but {error}"));
        let sent = picked(sent.note(notes::STILL_RUNNING), value, token).await;
        return Ok(Written::Done(sent));
    }
    if is_no_such_option(&error) {
        return Err(no_such_option(&error));
    }
    Err(element_refusal(Some(token.index), error))
}

/// `set_value` named an option the combo box or list does not have.
fn no_such_option(error: &Error) -> Refusal {
    let detail = error.to_string();
    let detail = detail
        .strip_prefix(crate::atspi::native::NO_SUCH_OPTION)
        .map_or(&*detail, |rest| rest.trim_start_matches(':').trim());
    Refusal::new(RefusalCode::InvalidArguments, detail.to_owned()).reason("option_not_found")
}

/// The longest wait for the field to handle the click that focuses it, before
/// keys are sent to it.
const CLICK_SETTLE: Duration = Duration::from_millis(80);

/// The longest wait for the toolkit to commit a typed value on focus-out, or a
/// picked option as its popup closes, before the value is read back.
const COMMIT_SETTLE: Duration = Duration::from_millis(150);

/// How long `set_value` waits for an opened combo box popup to list its
/// options.
const POPUP_OPTIONS_WAIT: Duration = Duration::from_millis(1500);
/// Pause between two reads of a value or a popup whose AT-SPI signals cannot
/// be watched.
const READ_GAP: Duration = Duration::from_millis(25);

/// A combo box whose options cannot be selected while it is closed: click it
/// open (the real pointer: XTest in the foreground, the session's own pointer
/// in the background), activate the option `value` names from the popup, and
/// press Escape if the popup is still open afterwards (an unknown option, or a
/// toolkit that keeps it open), so no popup is left behind. Returns the focus
/// guard report and a warning when the popup could not be closed.
fn pick_from_popup(
    hold: &KeyHold,
    window: Window,
    token: &TokenElement,
    value: &str,
    foreground: bool,
) -> anyhow::Result<(Option<FocusGuardReport>, Option<String>)> {
    let (req, xid) = (hold.request(), window.id);
    let (lx, ly) = element_local_center(window.pid, token, xid)?;
    let popup_open = || crate::atspi::options_showing_token(token);
    let escape = Keystrokes::Chord("Escape", &[]);
    let close_popup = |req: Request<'_>| -> anyhow::Result<()> {
        if !popup_open() {
            return Ok(());
        }
        if foreground {
            return escape.by_xtest(req);
        }
        escape
            .to_window_behind(req, &hold.cursor_id, window)
            .map(drop)
    };
    // Toolkits put the popup's rows in objects of their own, so any change in
    // the application is a reason to look again.
    let changes = std::cell::RefCell::new(ValueSignal(token.object().ok().map(Changes::of_app)));
    let pause = |left: Duration| changes.borrow_mut().wait(left);
    let pick = || {
        pick_listed_option(value, POPUP_OPTIONS_WAIT, pause, || {
            crate::atspi::activate_option_token(token, value)
        })
    };
    let open_and_pick =
        |req: Request<'_>| pick_then_close(pick, pause, popup_open, || close_popup(req));
    if foreground {
        // Open, pick and close in one hold, so the focus goes back once the
        // popup is gone instead of closing it before the pick.
        let (x, y) = rounded(window_local_to_screen(xid, lx, ly)?);
        let (options, mode) = (ForegroundOptions::pointer(), session_policy().menu);
        let front = ForegroundGuard::acquire(req, window, options, mode)?;
        let warning = front.run(|req| {
            send_click_xtest_desktop(req, x, y, 1, 1)?;
            open_and_pick(req)
        })?;
        return Ok((None, warning));
    }
    let (warning, guard) = guarded(req, Some(window.pid), || {
        background_click(req, &hold.cursor_id, xid, (lx as i32, ly as i32), 1, 1)?;
        open_and_pick(req)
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
        format!("The combo box popup may still be open: closing it failed ({error:#}).")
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

/// Retry `activate` until the opened popup answers with its options or `wait`
/// runs out, with a `pause` between two tries that gets the time left and ends
/// early when the application changed. A popup whose every read answered and
/// that still lists no options has no option `value` names: the same
/// `no_such_option` refusal as an unknown option. One whose options could not
/// be read stays an error, since a populated popup can be unreadable too.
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
    use cua_driver_core::action_record::ActionEffect;

    #[test]
    fn a_file_chooser_keeping_the_basename_counts_as_committed() {
        let path = "/home/user/Desktop/tone.wav";
        assert!(path_normalised_to_basename(path, "tone.wav"));
        assert!(!path_normalised_to_basename(path, "other.wav"));
        assert!(!path_normalised_to_basename("tone.wav", "tone.wav"));
    }

    #[test]
    fn a_pick_is_confirmed_only_by_the_option_showing() {
        let judge = |shown: Option<&str>| {
            let sent = super::super::sent::behind(ActionTransport::LinuxAtSpiValue);
            judged(sent, "Medium", shown.map(str::to_owned))
        };
        let confirmed = judge(Some("Medium")).record.effect;
        assert_eq!(confirmed, ActionEffect::Confirmed);
        let old = judge(Some("Small"));
        assert_eq!(old.record.effect, ActionEffect::Unverifiable);
        assert_eq!(old.notes, [notes::reads_back("Small")]);
        assert_eq!(judge(None).record.effect, ActionEffect::Unverifiable);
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
        assert!(is_no_such_option(&error), "{error}");
        let refused = no_such_option(&error);
        let fault = refused.fault().unwrap();
        assert_eq!(fault.reason, Some("option_not_found"));
        assert_eq!(fault.detail, "no option \"Blue\"; it lists no options");
    }

    #[test]
    fn an_unreadable_popup_is_never_reported_as_having_no_such_option() {
        let error = pick_listed_option("Blue", Duration::ZERO, std::thread::sleep, || {
            Ok(OptionPick::Unavailable)
        })
        .unwrap_err();
        assert!(!is_no_such_option(&error), "{error}");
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
}

#[cfg(test)]
#[test]
fn foreground_on_wayland_types_over_the_field_only_with_foreground_input() {
    // Wayland: only an explicit foreground request, and only while the
    // session's foreground input is available.
    assert!(!may_type_for(true, false, false));
    assert!(!may_type_for(true, false, true));
    assert!(!may_type_for(true, true, false));
    assert!(may_type_for(true, true, true));
    // X11: foreground always types, and background types with real input.
    assert!(may_type_for(false, true, false));
    assert!(!may_type_for(false, false, false));
    assert!(may_type_for(false, false, true));
}

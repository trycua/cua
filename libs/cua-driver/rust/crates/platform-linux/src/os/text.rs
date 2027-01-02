// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::{
    budget::{paced, text_typing_budget},
    cursor,
    element::{grab_focus, keyboard_window, prove_token_element, refuse_if_disabled},
    key::Keyboard,
    reach,
    refuse::{atspi_write, cautioned, element_refusal, may_have_landed, stale_element, worked},
    sent::{behind, in_front, on_focused, terminal, typed, Keystrokes},
    Native,
};
use crate::{
    atspi::{input_may_have_landed, native::ObjectRef, TokenElement, WrittenEditable},
    input::{
        action::spawn_blocking_bounded,
        delivery::{BackgroundUnavailable, DeliveryMode},
        focus_guard::guarded,
        focus_report::with_focus_guard,
        real_keyboard_input_available, Request, TypePacing,
    },
    interaction::{session_policy, ForegroundGuard, Front},
    toolkit::{is_chromium_embedder, is_webkitgtk_embedder},
    tty::{inject_terminal_input, is_terminal_process},
    type_text_readback::{
        type_text_key_events_verdict_result, type_text_verdict_result, AxTypeContext,
    },
    wayland::{
        agent_seat::{
            DeliveryRoute::{self, Background, Foreground},
            Input as SeatInput,
        },
        gate::{self, InputGate},
        is_inject_mode, is_wayland,
        keyboard_route::{self, KeyboardVia},
        seat_input,
    },
};
use cua_driver_core::os::Sent;
use cua_driver_core::{
    action_record::ActionTransport,
    desktop_state::{spawn_blocking, Window},
    os::{Aimed, Attempt, DeliveryOutcome, Input, Refusal, Text},
    typed_text::ReadbackVerdict,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone)]
pub(crate) struct Aim {
    keyboard: Keyboard,
    text: Arc<str>,
    pacing: TypePacing,
    /// The window is a terminal whose pty nobody found.
    terminal: bool,
}

impl Aim {
    fn budget(&self) -> Duration {
        text_typing_budget(&self.text) + paced(self.text.chars().count(), self.pacing)
    }

    /// A web renderer's accessibility bridge may echo a write that never
    /// reaches renderer-owned state, so such a page takes real key events.
    fn web(&self) -> bool {
        let pid = self.keyboard.window.pid;
        is_chromium_embedder(pid) || is_webkitgtk_embedder(pid)
    }

    /// Whole-window text of an isolated seat.
    fn isolated(&self) -> bool {
        self.keyboard.seat == Some(Background)
    }

    fn keystrokes(&self) -> Keystrokes<'_> {
        Keystrokes::Text(&self.text, self.pacing)
    }

    /// Whether the window belongs to a terminal emulator.
    async fn is_terminal(&self) -> bool {
        let Window { pid, id: xid } = self.keyboard.window;
        is_terminal_process(pid)
            || spawn_blocking(move || crate::terminal::is_terminal_window(xid))
                .await
                .unwrap_or(false)
    }

    /// Whether the addressed element is the screen of a terminal emulator.
    async fn names_a_terminal(&self) -> bool {
        let named = self.keyboard.element.as_ref().is_some_and(|element| {
            let role = &element.observed.role;
            role.eq_ignore_ascii_case("terminal")
        });
        !is_wayland() && named && self.is_terminal().await
    }
}

fn seat_text(text: &str, route: DeliveryRoute) -> Result<SeatInput, Refusal> {
    SeatInput::text(text, route).map_err(|error| seat_input::refusal(route, error.to_string()))
}

type Act = Aimed<Native, Text, Aim>;

impl Native {
    pub(super) async fn send_text(&self, input: Input<Self, Text>) -> Sent {
        if input.desktop {
            return self.text_screen(input).await;
        }
        let mut act = Aimed::prepare(self, input, Self::text_aim, Self::text_show).await?;
        if act.input.point.is_some() && !self.text_focus_at(&mut act).await? {
            act.focus(self).await?;
        }
        if let Attempt::Done(sent) = self.control_insert_text(&mut act).await? {
            return Ok(sent);
        }
        act.deliver(self, Self::text_front, Self::bg_text, Self::fg_text)
            .await
    }

    async fn text_screen(&self, input: Input<Self, Text>) -> Result<DeliveryOutcome, Refusal> {
        let Text { text, delay_ms, .. } = input.action;
        let pacing = TypePacing::requested(delay_ms);
        reach::admit_desktop_keys().await?;
        cursor::reveal_keyboard(&self.state, &input.call, 0, 0, None, None, false).await;
        let budget = text_typing_budget(&text) + paced(text.chars().count(), pacing);
        let sent = spawn_blocking_bounded("desktop type_text", budget, move |req| {
            if is_wayland() {
                return wayland_focused_paced(req, &text, pacing).map(drop);
            }
            Keystrokes::Text(&text, pacing).by_xtest(req)
        });
        worked(sent.await)?;
        Ok(on_focused())
    }

    async fn text_aim(&self, input: &Input<Self, Text>) -> Result<Aim, Refusal> {
        let delivery = input.call.delivery;
        let text = input.action.text.as_str();
        let window = keyboard_window(input.pid, input.window_id).await?;
        let pid = window.pid;
        let element = prove_token_element(pid, &input.element).await?;
        refuse_if_disabled(pid, input.window_id, element.as_ref()).await?;
        let child = element.is_some() || input.point.is_some();
        // An isolated seat types into the whole window. A named child keeps to
        // the accessibility route.
        let seat = seat_input::route(delivery).filter(|route| *route == Foreground || !child);
        if let Some(route) = seat {
            if input.window_id.is_none() {
                return Err(seat_input::refusal(route, "text needs an exact window_id"));
            }
            seat_text(text, route)?;
        }
        if seat != Some(Background) {
            reach::admit_chromium(pid, delivery)?;
            if element.is_none() {
                reach::admit_wayland_focus(delivery, true)?;
            }
            if child {
                reach::admit_webkit_keys(pid, delivery)?;
            }
        }
        Ok(Aim {
            keyboard: Keyboard {
                window,
                element,
                seat,
            },
            text: text.into(),
            pacing: TypePacing::requested(input.action.delay_ms),
            terminal: false,
        })
    }

    async fn text_show(&self, act: &Act) {
        let (call, point) = (&act.input.call, act.input.point);
        act.aim.keyboard.reveal(self, call, point, true).await;
    }

    async fn text_focus_at(&self, act: &mut Act) -> Result<bool, Refusal> {
        let (call, point) = (&act.input.call, act.input.point);
        act.aim.keyboard.focus_at(self, call, point).await
    }

    fn text_front(&self, act: &Act) -> Option<Front> {
        let (aim, mode) = (&act.aim, session_policy().typing);
        aim.keyboard.front(mode, aim.budget())
    }
}

impl Native {
    /// AX addressing names one exact editable, and this route is focus-free.
    /// It comes before keys, which only reach whatever has the focus.
    async fn control_insert_text(&self, act: &mut Act) -> Result<Attempt, Refusal> {
        let (aim, delivery) = (&mut act.aim, act.input.call.delivery);
        if aim.isolated() {
            return Ok(Attempt::Fallback);
        }
        aim.keyboard.admit_after_click(act.input.point).await?;
        let direct = aim.keyboard.seat.is_some() || is_inject_mode();
        // Renderer EditableText writes can update the accessible value without
        // emitting the DOM input event. Where real keys reach the named field,
        // Chromium/WebKit see the same event sequence as from a user.
        let keys = direct || (is_wayland() && delivery.is_foreground());
        let element = aim.keyboard.element.clone();
        if let Some(element) = element.filter(|_| !(keys && aim.web())) {
            match into_element(aim, &element, delivery).await? {
                Ok(sent) => return Ok(Attempt::Done(sent)),
                Err(_) if direct => {}
                // VTE has no EditableText, so this write always fails there.
                Err(error) => {
                    aim.terminal = aim.names_a_terminal().await;
                    if !aim.terminal && !delivery.is_foreground() {
                        return Err(not_into_element(&error));
                    }
                }
            }
        }
        if direct || is_wayland() {
            return Ok(Attempt::Fallback);
        }
        // A named terminal keeps its first answer: a second lookup that failed
        // would send the text on to the untargeted routes.
        aim.terminal = aim.terminal || aim.is_terminal().await;
        if aim.terminal {
            // Terminals expose an editable text area that AT-SPI `insertText`
            // would aim at, but the write never reaches the pty. The pty
            // master skips the X event queue entirely. If it can't be found,
            // keys go to the window's own focus, which is its screen.
            aim.keyboard.element = None;
            let (Window { pid, id: xid }, text) = (aim.keyboard.window, aim.text.clone());
            let sent = spawn_blocking_bounded("type_text terminal", aim.budget(), move |_| {
                inject_terminal_input(pid, xid, &text)
            });
            if worked(sent.await)? {
                return Ok(Attempt::Done(terminal(delivery)));
            }
        }
        Ok(Attempt::Fallback)
    }

    async fn bg_text(&self, act: Act) -> Result<DeliveryOutcome, Refusal> {
        let (call, aim) = (&act.input.call, act.aim);
        let Window { pid, id: xid } = aim.keyboard.window;
        if let Some(route) = aim.keyboard.seat {
            let text = seat_text(&aim.text, route)?;
            return match route {
                Foreground => aim.keyboard.by_primary_seat(call, text).await,
                Background => seat_input::send(call, pid, xid, route, text).await,
            };
        }
        if is_inject_mode() {
            let text = aim.text.clone();
            let send = move || crate::wayland::inject_type_text(Request::default(), pid, &text);
            return aim.keyboard.by_injection(call, send).await;
        }
        if is_wayland() {
            // Keys go to the focused surface: the protocol addresses no window.
            return Err(BackgroundUnavailable::FocusedInputOnly.refusal());
        }
        let cursor_id = cursor::mpx_key(&self.state, call);
        // With a focus-free real keyboard available, type where the widget
        // focus is — exactly what a physical keyboard does after the click that
        // focused the field. The blind AT-SPI editable search below can pick a
        // different editable of the app (it "succeeded" into GIMP's wrong entry
        // and VS Code's search box); it stays for hosts without that keyboard.
        if real_keyboard_input_available() {
            let chars = aim.text.chars().count();
            let sent = spawn_blocking_bounded("type_text", aim.budget(), move |req| {
                let keys = || {
                    let window = aim.keyboard.window;
                    aim.keystrokes().to_window_behind(req, &cursor_id, window)
                };
                guarded(req, Some(pid), keys)
            });
            let (report, guard) = worked(sent.await)?;
            return typed(&report, guard.as_ref(), chars);
        }
        if aim.terminal {
            return Err(reach::no_background_keyboard());
        }
        without_keyboard(aim).await
    }

    /// Foreground means the caller explicitly permits activation: behave like
    /// a user. GrabFocus the indexed element when one was given, then type
    /// REAL key events. The AT-SPI EditableText probes of the background are
    /// skipped on purpose: on large trees (LibreOffice) they stall for the
    /// full bus timeout, Chromium/WebKitGTK echo them without the renderer
    /// seeing the input, and for a spreadsheet cell / canvas they would target
    /// the wrong widget anyway.
    fn fg_text(&self, front: &ForegroundGuard, act: &Act) -> Result<DeliveryOutcome, Refusal> {
        let (aim, xid) = (&act.aim, act.aim.keyboard.window.id);
        let sent = if is_wayland() {
            let gated = gate::required(xid);
            // Resolved before the window is activated, so the shared focus
            // tracker is subscribed before the compositor sends the event.
            let frame = gated.then(|| gated_frame(front.request(), aim)).flatten();
            let typed = front.run(|req| type_into_focused_surface(req, aim, gated, frame.as_ref()));
            typed.map(|(via, verdict)| {
                let verdict = verdict.unwrap_or(ReadbackVerdict::Unverifiable);
                keyboard_route::noted(type_text_key_events_verdict_result(verdict), via)
            })
        } else {
            let typed = front.run(|req| {
                if let Some(element) = &aim.keyboard.element {
                    grab_focus(req, element)?;
                }
                aim.keystrokes().by_xtest(req)
            });
            typed.map(|()| in_front(ActionTransport::LinuxXTest))
        };
        sent.map_err(|error| element_refusal(aim.keyboard.index(), error))
    }
}

/// Write into the named element, or say why another route may still try it.
/// Text that was sent and failed ends the call: keys on top would type twice.
async fn into_element(
    aim: &Aim,
    element: &TokenElement,
    delivery: DeliveryMode,
) -> Result<anyhow::Result<DeliveryOutcome>, Refusal> {
    let Window { pid, id: xid } = aim.keyboard.window;
    let (index, budget) = (element.index, text_typing_budget(&aim.text));
    let (target, text) = (element.clone(), aim.text.clone());
    let write = move |req: Request<'_>| crate::atspi::type_into_token_target(req, &target, &text);
    let (written, guard) = atspi_write("type_text", budget, delivery, pid, xid, write).await?;
    match written {
        Ok(written) => {
            let foreground = delivery.is_foreground();
            let sent = read_back(pid, Some(index), written, &aim.text, foreground).await;
            Ok(Ok(with_focus_guard(sent, guard.as_ref())))
        }
        Err(error) if input_may_have_landed(&error) => Err(may_have_landed(&error)),
        Err(error) => stale_element(index, &error).map_or(Ok(Err(error)), Err),
    }
}

/// End a failed background write into the element named by `element_token`.
///
/// It must not retry through an untargeted route: the focused widget can be
/// another field, so succeeding there would write into a control the caller
/// did not name.
fn not_into_element(error: &anyhow::Error) -> Refusal {
    if error.is::<crate::atspi::native::QtLineEditSetsText>() {
        BackgroundUnavailable::QtLineEditSetsText.refusal()
    } else {
        BackgroundUnavailable::FocusedInputOnly.refusal()
    }
}

#[cfg(test)]
#[test]
fn a_targeted_background_type_failure_never_falls_through_to_another_field() {
    let rejected = anyhow::anyhow!("element 2 is not writable through AT-SPI EditableText");
    let qt = crate::atspi::native::QtLineEditSetsText.into();
    for (error, said) in [(rejected, "focus"), (qt, "setText")] {
        let refusal = not_into_element(&error);
        assert_eq!(refusal.code(), "background_unavailable");
        assert!(refusal.to_string().contains(said), "{refusal}");
    }
}

/// Poll the written AT-SPI accessible briefly (so async toolkits such as
/// Firefox/Gecko e10s can post their updated text cache) and tell honestly
/// what the read-back shows. ATK's EditableText adaptor returns true
/// unconditionally, so an accepted write alone proves nothing.
async fn read_back(
    pid: u32,
    element: Option<usize>,
    written: WrittenEditable,
    text: &str,
    foreground: bool,
) -> DeliveryOutcome {
    let text = text.to_owned();
    let read = spawn_blocking(move || accessible_verdict(pid, &written, &text)).await;
    let read = read.unwrap_or((false, ReadbackVerdict::Unverifiable));
    judged(element, foreground, read)
}

/// What the write did, from whether the app is Chromium and what the written
/// accessible read back.
fn judged(
    element_index: Option<usize>,
    foreground: bool,
    (chromium_embedder, verdict): (bool, ReadbackVerdict),
) -> DeliveryOutcome {
    let ctx = AxTypeContext {
        chromium_embedder,
        element_index,
        foreground,
    };
    type_text_verdict_result(ctx, verdict)
}

/// Chromium's bridge can echo writes the renderer never observed.
fn accessible_verdict(pid: u32, written: &WrittenEditable, text: &str) -> (bool, ReadbackVerdict) {
    if is_chromium_embedder(pid) {
        return (true, ReadbackVerdict::Unverifiable);
    }
    (false, crate::atspi::verify_typed(written, text))
}

/// `wayland::type_text_focused`, one call per character when `pacing` is
/// positive. Wayland backends send a whole string in one request, so the
/// default needs no batching here.
fn wayland_focused_paced(
    req: Request<'_>,
    text: &str,
    pacing: TypePacing,
) -> anyhow::Result<Option<KeyboardVia>> {
    if pacing.is_batched() {
        return crate::wayland::type_text_focused(req, text);
    }
    crate::wayland::type_text_focused_paced(req, text, Duration::from_millis(pacing.delay_ms))
}

fn bounded_step(req: Request<'_>, cap: Duration) -> Duration {
    req.deadline(cap).saturating_duration_since(Instant::now())
}

struct GatedReadbackHost<'a> {
    req: Request<'a>,
    gate: &'a dyn InputGate,
    object_ref: &'a ObjectRef,
    changes: Option<crate::atspi::Changes>,
    deadline: Instant,
}

impl cua_driver_core::typed_text::ReadbackHost for GatedReadbackHost<'_> {
    fn remaining(&mut self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    fn read(&mut self, timeout: Duration) -> cua_driver_core::typed_text::ReadbackValue {
        crate::atspi::read_readback_ref(self.object_ref, timeout)
    }

    fn still_focused(&mut self, timeout: Duration) -> bool {
        self.gate
            .keeps_keyboard(self.req, timeout.min(gate::CLIENT_PROBE_STEP_TIMEOUT))
    }

    fn pause(&mut self, left: Duration) {
        self.changes
            .get_or_insert_with(|| crate::atspi::Changes::of(self.object_ref))
            .pause(crate::type_text_readback::READBACK_POLL_INTERVAL, left);
    }
}

/// The accessible frame of a window that takes keys only inside its input
/// gate. Resolved before activation, so the shared focus tracker is subscribed
/// before the compositor sends the focus event.
fn gated_frame(req: Request<'_>, aim: &Aim) -> Option<ObjectRef> {
    let Window { pid, id } = aim.keyboard.window;
    crate::atspi::window_frame(pid, id, bounded_step(req, gate::FRAME_RESOLVE_BUDGET))
}

/// Wait for a gated keystroke sequence to be observed by the input gate and
/// (when a writable editable was snapshotted before typing) reflected in
/// AT-SPI while the window still holds focus, before the prior window is
/// restored.
fn verify_gated_typing(
    req: Request<'_>,
    window_id: u64,
    text: &str,
    target: Option<&crate::atspi::WrittenEditable>,
    frame: Option<&ObjectRef>,
) -> anyhow::Result<ReadbackVerdict> {
    use cua_driver_core::typed_text::poll_readback_guarded;
    use gate::{
        format_focus_lost_after_send, GateDrain, KEY_READBACK_BUDGET, POST_SEND_SYNC_TIMEOUT,
    };
    let gate = gate::armed(req, window_id)?;
    match gate.drain(req) {
        GateDrain::Ready => {}
        GateDrain::Dropped | GateDrain::Incomplete => {
            // The gate is disarmed right after this body returns and reports
            // `input_interrupted` or `input_unverified` itself.
            return Ok(ReadbackVerdict::Unverifiable);
        }
    }
    if let Some(written) = target {
        let mut host = GatedReadbackHost {
            req,
            gate,
            object_ref: &written.object_ref,
            changes: None,
            deadline: req.deadline(KEY_READBACK_BUDGET),
        };
        let guarded = poll_readback_guarded(text, &written.before, &mut host);
        if guarded.focus_lost && !matches!(guarded.verdict, ReadbackVerdict::Confirmed { .. }) {
            anyhow::bail!(
                "{}",
                format_focus_lost_after_send(window_id, text.chars().count())
            );
        }
        return Ok(guarded.verdict);
    }
    // No readable editable was snapshotted (for example an empty window,
    // password field, or terminal). When the window is registered on AT-SPI,
    // perform one bounded state query so the client's main loop completes a
    // round-trip before focus is restored, without a blind sleep.
    if let Some(frame) = frame {
        crate::atspi::sync_frame(frame, bounded_step(req, POST_SEND_SYNC_TIMEOUT));
    }
    Ok(ReadbackVerdict::Unverifiable)
}

/// Type real key events into the focused surface, with the named element
/// holding its keyboard focus.
fn type_into_focused_surface(
    req: Request<'_>,
    aim: &Aim,
    gated: bool,
    frame: Option<&ObjectRef>,
) -> anyhow::Result<(Option<KeyboardVia>, Option<ReadbackVerdict>)> {
    let (xid, text) = (aim.keyboard.window.id, &aim.text);
    let element = aim.keyboard.element.as_ref();
    if let Some(element) = element {
        grab_focus(req, element)?;
    }
    if !gated {
        return Ok((wayland_focused_paced(req, text, aim.pacing)?, None));
    }
    gate::armed(req, xid)?.confirm_keyboard_ready(req, frame)?;
    let mut target = None;
    if !aim.web() && cua_driver_core::typed_text::supports_key_readback(text) {
        let budget = bounded_step(req, gate::FOCUS_SNAPSHOT_BUDGET);
        target = match element {
            Some(element) => crate::atspi::snapshot_token_editable(element, text, budget),
            None => frame.and_then(|frame| {
                crate::atspi::snapshot_focused_editable_in_frame(frame, text, budget)
            }),
        };
    }
    gate::armed(req, xid)?.holds(req)?;
    let via = wayland_focused_paced(req, text, aim.pacing)?;
    if text.is_empty() {
        return Ok((via, None));
    }
    let verdict = verify_gated_typing(req, xid, text, target.as_ref(), frame)?;
    Ok((via, Some(verdict)))
}

/// Focus-free text for an X11 window that is no terminal and no named element,
/// on a host that can't add the agent's own keyboard.
async fn without_keyboard(aim: Aim) -> Result<DeliveryOutcome, Refusal> {
    let Window { pid, id: xid } = aim.keyboard.window;
    let (budget, text) = (aim.budget(), aim.text);
    // If a NON-editable input holds keyboard focus (a spreadsheet cell, a
    // canvas), the AT-SPI editable search below would grab the wrong field
    // (e.g. gnumeric's name box instead of the selected cell).
    let focus = spawn_blocking(move || crate::atspi::focused_is_editable(pid).ok().flatten());
    if focus.await.ok().flatten() == Some(false) {
        return Err(reach::no_background_keyboard());
    }
    // AT-SPI EditableText first (focus-free, works for Qt6/GTK4).
    let source = text.clone();
    let write = move |req: Request<'_>| crate::atspi::insert_text_target(req, pid, &source);
    let write_budget = text_typing_budget(&text);
    let delivery = DeliveryMode::BackgroundStrict;
    match atspi_write("type_text", write_budget, delivery, pid, xid, write).await? {
        (Ok(Some(written)), guard) => {
            let sent = read_back(pid, None, written, &text, false).await;
            return Ok(with_focus_guard(sent, guard.as_ref()));
        }
        (Err(error), _) if input_may_have_landed(&error) => return Err(may_have_landed(&error)),
        _ => {}
    }
    // No editable exposed. Qt5 doesn't expose widgets when unfocused.
    let source = text.clone();
    let qt5 = spawn_blocking_bounded("Qt5 type_text", budget, move |req| {
        qt5_write(req, pid, xid, &source)
    });
    if let Ok(Ok((written, warning))) = qt5.await {
        match written {
            Ok(Some(read)) => return cautioned(Ok(judged(None, false, read)), warning),
            Err(error) if input_may_have_landed(&error) => {
                return cautioned(Err(may_have_landed(&error)), warning)
            }
            _ => {}
        }
    }
    // Tk apps have no AT-SPI bridge and take Tk's `send` command.
    let tk = spawn_blocking_bounded("Tk type_text", budget, move |_| {
        crate::input::inject_tk_send(&text)
    });
    if matches!(tk.await, Ok(Ok(true))) {
        return Ok(behind(ActionTransport::LinuxXSendEvent));
    }
    Err(reach::no_background_keyboard())
}

/// Qt5 maps its own GUI library; only then is the synthetic-FocusIn bridge
/// workaround worth two extra AT-SPI walks.
fn is_qt5_process(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/maps"))
        .map(|maps| maps.contains("libQt5Gui") || maps.contains("libQt5Widgets"))
        .unwrap_or(false)
}

/// Send a synthetic FocusIn to make Qt5's AT-SPI bridge expose the widget
/// tree, type via AT-SPI, then send FocusOut. The X11 active window stays.
fn qt5_write(
    req: Request<'_>,
    pid: u32,
    xid: u64,
    text: &str,
) -> anyhow::Result<WrittenWithFocus<Option<(bool, ReadbackVerdict)>>> {
    if !is_qt5_process(pid) {
        anyhow::bail!("not a Qt5 process; synthetic-FocusIn bridge workaround skipped");
    }
    with_synthetic_focus(
        || {
            crate::input::send_focus_in(req, xid)?;
            crate::input::settle_client(xid, Duration::from_millis(100));
            Ok(())
        },
        // Try AT-SPI again now that widgets should be exposed, and
        // read back while synthetic focus still keeps them exposed.
        || {
            let written = crate::atspi::insert_text_target(req, pid, text)?;
            Ok(written.map(|written| accessible_verdict(pid, &written, text)))
        },
        || crate::input::send_focus_out(req, xid),
    )
}

/// What the write between FocusIn and FocusOut did, and what a failed FocusOut
/// left behind.
type WrittenWithFocus<T> = (anyhow::Result<T>, Option<String>);

/// Send FocusIn (Qt5 exposes its widget tree only to a focused window), which
/// returns once the app has handled it, write, then FocusOut. A failed
/// FocusOut is kept beside the write's outcome instead of replacing it: the
/// write may already have landed.
fn with_synthetic_focus<T>(
    focus_in: impl FnOnce() -> anyhow::Result<()>,
    write: impl FnOnce() -> anyhow::Result<T>,
    focus_out: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<WrittenWithFocus<T>> {
    focus_in()?;
    let written = write();
    let left = focus_out().err().map(|error| {
        format!(
            "The window may still act as focused: the FocusOut after the text failed ({error})."
        )
    });
    Ok((written, left))
}

#[cfg(test)]
#[test]
fn a_failed_focus_out_never_hides_a_write_that_was_sent() {
    let lost = || Err(anyhow::anyhow!("X11 connection lost"));
    let (written, left) = with_synthetic_focus(|| Ok(()), || Ok(7), lost).unwrap();
    assert_eq!(written.unwrap(), 7);
    assert!(left.unwrap().contains("X11 connection lost"));
}

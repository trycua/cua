// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::{
    backend::Native,
    budget::{paced, text_typing_budget},
    cursor,
    element::{
        focus_nested_inject_target, grab_focus, keyboard_window, prove_token_element,
        refuse_if_disabled,
    },
    key::Keyboard,
    reach,
    refuse::{
        atspi_write, cautioned, element_refusal, input_refusal, stale_element,
        text_may_have_landed, worked,
    },
    sent::{background_virtual_text, is_popup_keyboard_grab, with_focus_guard, KeyRoute},
};
use crate::{
    atspi::{native::ObjectRef, TokenElement, WrittenEditable},
    input::{
        action::spawn_blocking_bounded,
        delivery::{BackgroundUnavailable, DeliveryMode},
        focus_guard::guarded,
        real_keyboard_input_available, ForegroundOptions, KeyboardDeliveryReport, Request,
        TypePacing,
    },
    interaction::{session_policy, with_target_foreground, with_x11_foreground},
    toolkit::{is_chromium_embedder, is_webkitgtk_embedder},
    tty::{inject_terminal_input, is_terminal_process},
    type_text_readback::{
        type_text_key_events_verdict_result, type_text_verdict_result, AxTypeContext,
    },
    wayland::{
        agent_seat::{
            DeliveryRoute::{Background, Foreground},
            Input as SeatInput,
        },
        gate::{self, InputGate},
        is_inject_mode, is_wayland,
        keyboard_route::{self, KeyboardVia},
        seat_input,
    },
};
use async_trait::async_trait;
use cua_driver_core::{
    action_record::{ActionEffect, ActionTransport},
    call::Call,
    desktop_state::spawn_blocking,
    os_backend::{Caution, DeliveryOutcome, Input, InputFault, Perform, Refusal, Text},
    typed_text::ReadbackVerdict,
};
use std::time::{Duration, Instant};

pub(crate) struct Aim {
    keyboard: Keyboard,
    text: String,
    pacing: TypePacing,
    /// Whole-window text of an isolated seat.
    isolated: Option<SeatInput>,
}

impl Aim {
    fn budget(&self) -> Duration {
        text_typing_budget(&self.text) + paced(self.text.chars().count(), self.pacing)
    }

    /// A web renderer's accessibility bridge may echo a write that never
    /// reaches renderer-owned state, so such a page takes real key events.
    fn web(&self) -> bool {
        is_chromium_embedder(self.keyboard.pid) || is_webkitgtk_embedder(self.keyboard.pid)
    }
}

#[async_trait]
impl Perform<Text> for Native {
    type Aim = Aim;

    async fn on_screen(&self, input: Input<Self, Text>) -> Result<DeliveryOutcome, Refusal> {
        let Text { text, delay_ms, .. } = input.action;
        let pacing = TypePacing::requested(delay_ms);
        reach::admit_desktop_keys().await?;
        cursor::reveal_keyboard(&self.state, &input.call, 0, 0, None, None, false).await;
        let wayland = is_wayland();
        let budget = text_typing_budget(&text) + paced(text.chars().count(), pacing);
        let sent = spawn_blocking_bounded("desktop type_text", budget, move |req| {
            if wayland {
                wayland_focused_paced(req, &text, pacing).map(drop)
            } else {
                crate::input::send_type_text_xtest_paced(req, &text, pacing)
            }
        });
        worked(sent.await)?;
        Ok(DeliveryOutcome::untargeted(if wayland {
            ActionTransport::LinuxLibei
        } else {
            ActionTransport::LinuxXTest
        }))
    }

    async fn aim(&self, input: &Input<Self, Text>) -> Result<Aim, Refusal> {
        let delivery = input.call.delivery;
        let text = input.action.text.clone();
        let (pid, xid) = keyboard_window(input.pid, input.window_id).await?;
        let element = prove_token_element(pid, &input.element, "type_text").await?;
        refuse_if_disabled(pid, input.window_id, element.as_ref(), "type_text").await?;
        let seat = seat_input::route(delivery);
        let window_required = |route, detail| match input.window_id {
            None => Err(seat_input::refusal(route, detail)),
            Some(_) => Ok(()),
        };
        let mut isolated = None;
        if seat == Some(Background) && element.is_none() && input.point.is_none() {
            let detail = "an exact window_id is required for isolated text";
            window_required(Background, detail)?;
            let typed = SeatInput::text(&text, Background);
            let typed =
                typed.map_err(|error| seat_input::refusal(Background, error.to_string()))?;
            isolated = Some(typed);
        } else {
            reach::admit_chromium(pid, delivery)?;
            if element.is_none() {
                reach::admit_wayland_focus(delivery, true)?;
            }
            if seat == Some(Foreground) {
                window_required(Foreground, "an exact window_id is required")?;
            }
            if element.is_some() || input.point.is_some() {
                reach::admit_webkit_keys(pid, delivery)?;
            }
        }
        Ok(Aim {
            keyboard: Keyboard {
                pid,
                xid,
                element,
                seat,
            },
            text,
            pacing: TypePacing::requested(input.action.delay_ms),
            isolated,
        })
    }

    async fn show(&self, input: &Input<Self, Text>, aim: &Aim) {
        let (call, point) = (&input.call, input.point);
        let Keyboard { pid, xid, seat, .. } = aim.keyboard;
        // The primary seat's click shows itself.
        if seat == Some(Foreground) && point.is_some() {
            if call.named_cursor().is_none() {
                cursor::announce_keyboard(call, pid, xid, None, point).await;
            }
            return;
        }
        aim.keyboard.reveal(self, call, point, true).await;
    }

    async fn focus_at(&self, input: &Input<Self, Text>, aim: &mut Aim) -> Result<bool, Refusal> {
        if aim.keyboard.seat == Some(Foreground) {
            seat_text(&aim.text)?;
        }
        if let Some(point) = input.point {
            aim.keyboard.focus_at(self, &input.call, point).await?;
        }
        Ok(true)
    }

    async fn behind(
        &self,
        input: Input<Self, Text>,
        mut aim: Aim,
    ) -> Result<DeliveryOutcome, Refusal> {
        let call = &input.call;
        if let Some(typed) = aim.isolated.take() {
            let Keyboard { pid, xid, .. } = aim.keyboard;
            return seat_input::send(call, pid, xid, Background, move || Ok(typed)).await;
        }
        if is_inject_mode() {
            return self.inject_text(call, aim).await;
        }
        let mut terminal = false;
        if let Some(element) = &aim.keyboard.element {
            // AX addressing names one exact editable, and this route is
            // focus-free.
            match into_element(&aim, element, call.delivery).await? {
                Ok(sent) => return Ok(sent),
                Err(error) => {
                    // VTE has no EditableText, so this write always fails there.
                    // The terminal route below reaches the named widget.
                    terminal = names_a_terminal(&aim).await;
                    if !terminal {
                        return Err(not_into_element(&error));
                    }
                }
            }
        }
        if is_wayland() {
            // Keys go to the focused surface: the protocol addresses no window.
            return Err(BackgroundUnavailable::FocusedInputOnly.refusal());
        }
        // A named terminal keeps its first answer: a second lookup that failed
        // would send the text on to the untargeted routes.
        if terminal || is_terminal_target(aim.keyboard.pid, aim.keyboard.xid).await {
            return into_terminal(call, aim).await;
        }
        x11_background_text(call, aim).await
    }

    async fn in_front(
        &self,
        input: Input<Self, Text>,
        aim: Aim,
    ) -> Result<DeliveryOutcome, Refusal> {
        let call = &input.call;
        if aim.keyboard.seat == Some(Foreground) {
            return self.seat_type(call, aim).await;
        }
        if is_inject_mode() {
            return self.inject_text(call, aim).await;
        }
        let wayland = is_wayland();
        let mut terminal = false;
        // Renderer EditableText writes can update the accessible value without
        // emitting the DOM input event. On native Wayland, focus the named
        // field and send real keyboard input so Chromium/WebKit observe the
        // same event sequence as a user.
        if let Some(element) = aim
            .keyboard
            .element
            .as_ref()
            .filter(|_| !(wayland && aim.web()))
        {
            // Try the addressed, focus-free route before keys, which only
            // reach whatever has the focus.
            match into_element(&aim, element, call.delivery).await? {
                Ok(sent) => return Ok(sent),
                Err(_) => terminal = names_a_terminal(&aim).await,
            }
        }
        if wayland {
            return wayland_foreground_text(aim).await;
        }
        if terminal || is_terminal_target(aim.keyboard.pid, aim.keyboard.xid).await {
            return into_terminal(call, aim).await;
        }
        x11_foreground_text(aim).await
    }
}

fn seat_text(text: &str) -> Result<SeatInput, Refusal> {
    SeatInput::text(text, Foreground)
        .map_err(|error| seat_input::refusal(Foreground, error.to_string()))
}

impl Native {
    async fn seat_type(&self, call: &Call, aim: Aim) -> Result<DeliveryOutcome, Refusal> {
        // Native editables retain their verifiable, addressed AT-SPI route.
        let native = aim.keyboard.element.as_ref().filter(|_| !aim.web());
        if let Some(element) = native {
            if let Ok(sent) = into_element(&aim, element, call.delivery).await? {
                return Ok(sent);
            }
        }
        let typed = seat_text(&aim.text)?;
        let Keyboard {
            pid, xid, element, ..
        } = aim.keyboard;
        seat_input::focus(self, call, pid, xid, element, None).await?;
        seat_input::send(call, pid, xid, Foreground, move || Ok(typed)).await
    }

    /// The private nested compositor can target the owning Wayland client
    /// directly. Establish widget-local focus first, without changing the
    /// compositor's focused toplevel, so keys reach the addressed control.
    async fn inject_text(&self, call: &Call, aim: Aim) -> Result<DeliveryOutcome, Refusal> {
        // Native toolkit editables have a stronger focus-free route than raw
        // compositor keyboard injection.
        let native = aim.keyboard.element.as_ref().filter(|_| !aim.web());
        if let Some(element) = native {
            if let Ok(sent) = into_element(&aim, element, call.delivery).await? {
                return Ok(sent);
            }
        }
        let Keyboard {
            pid, xid, element, ..
        } = aim.keyboard;
        focus_nested_inject_target(&self.state, call, pid, xid, element, None).await?;
        let sent = spawn_blocking(move || {
            crate::wayland::inject_type_text(Request::default(), pid, &aim.text)
        });
        worked(sent.await)?;
        let transport = if call.delivery.is_foreground() {
            ActionTransport::LinuxCuaCompositorInject
        } else {
            ActionTransport::LinuxXSendEvent
        };
        Ok(DeliveryOutcome::sent(transport, call.delivery))
    }
}

/// Write into the named element, or say why another route may still try it.
/// Text that was sent and failed ends the call: keys on top would type twice.
async fn into_element(
    aim: &Aim,
    element: &TokenElement,
    delivery: DeliveryMode,
) -> Result<anyhow::Result<DeliveryOutcome>, Refusal> {
    let Keyboard { pid, xid, .. } = aim.keyboard;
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
        Err(error) => {
            if let Some(stale) = stale_element("type_text", index, &error) {
                return Err(stale);
            }
            if crate::atspi::input_may_have_landed(&error) {
                return Err(text_may_have_landed(&error));
            }
            Ok(Err(error))
        }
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
        assert_eq!(refusal.code().as_deref(), Some("background_unavailable"));
        assert!(refusal.to_string().contains(said), "{refusal}");
    }
}

/// Whether the addressed element is the screen of a terminal emulator.
async fn names_a_terminal(aim: &Aim) -> bool {
    let named = aim.keyboard.element.as_ref().is_some_and(|element| {
        let role = &element.observed.role;
        role.eq_ignore_ascii_case("terminal")
    });
    !is_wayland() && named && is_terminal_target(aim.keyboard.pid, aim.keyboard.xid).await
}

/// Whether the target window belongs to a terminal emulator.
async fn is_terminal_target(pid: u32, xid: u64) -> bool {
    is_terminal_process(pid)
        || spawn_blocking(move || crate::terminal::is_terminal_window(xid))
            .await
            .unwrap_or(false)
}

/// Poll the written AT-SPI accessible briefly (so async toolkits such as
/// Firefox/Gecko e10s can post their updated text cache) and tell honestly
/// what the read-back shows. ATK's EditableText adaptor returns true
/// unconditionally, so an accepted write alone proves nothing.
async fn read_back(
    pid: u32,
    element_index: Option<usize>,
    written: WrittenEditable,
    text: &str,
    foreground: bool,
) -> DeliveryOutcome {
    let text = text.to_owned();
    let read = spawn_blocking(move || accessible_verdict(pid, &written, &text)).await;
    let (chromium_embedder, verdict) = read.unwrap_or((false, ReadbackVerdict::Unverifiable));
    let ctx = AxTypeContext {
        chromium_embedder,
        element_index,
        foreground,
    };
    type_text_verdict_result(ctx, verdict)
}

/// Whether Chromium shows the text, and what the written accessible reads
/// back. Its bridge can echo writes the renderer never observed.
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
fn gated_frame(req: Request<'_>, pid: u32, window_id: u64) -> Option<ObjectRef> {
    crate::atspi::window_frame(
        pid,
        window_id,
        bounded_step(req, gate::FRAME_RESOLVE_BUDGET),
    )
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

/// Type real key events into the focused surface, with the target window
/// focused and the named element holding its keyboard focus.
async fn wayland_foreground_text(aim: Aim) -> Result<DeliveryOutcome, Refusal> {
    let (index, web, budget) = (aim.keyboard.index(), aim.web(), aim.budget());
    let sent = spawn_blocking_bounded("type_text", budget, move |req| {
        let Keyboard { pid, xid, .. } = aim.keyboard;
        let gated = gate::required(xid);
        let frame = gated.then(|| gated_frame(req, pid, xid)).flatten();
        with_target_foreground(req, pid, xid, session_policy().typing, |req| {
            type_into_focused_surface(req, &aim, web, gated, frame.as_ref())
        })
    });
    let sent = sent.await.map_err(Refusal::task)?;
    let (via, verdict) = sent.map_err(|error| element_refusal("type_text", index, error))?;
    let verdict = verdict.unwrap_or(ReadbackVerdict::Unverifiable);
    Ok(keyboard_route::noted(
        type_text_key_events_verdict_result(verdict),
        via,
    ))
}

fn type_into_focused_surface(
    req: Request<'_>,
    aim: &Aim,
    web: bool,
    gated: bool,
    frame: Option<&ObjectRef>,
) -> anyhow::Result<(Option<KeyboardVia>, Option<ReadbackVerdict>)> {
    let (xid, text) = (aim.keyboard.xid, &aim.text);
    let element = aim.keyboard.element.as_ref();
    if let Some(element) = element {
        grab_focus(req, element)?;
    }
    if !gated {
        return Ok((wayland_focused_paced(req, text, aim.pacing)?, None));
    }
    gate::armed(req, xid)?.confirm_keyboard_ready(req, frame)?;
    let mut target = None;
    if !web && cua_driver_core::typed_text::supports_key_readback(text) {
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

fn xtest_typing(req: Request<'_>, aim: &Aim) -> anyhow::Result<KeyRoute> {
    let (opts, mode) = (ForegroundOptions::keyboard(), session_policy().typing);
    with_x11_foreground(req, aim.keyboard.xid, opts, mode, |req| {
        if let Some(element) = &aim.keyboard.element {
            grab_focus(req, element)?;
        }
        crate::input::send_type_text_xtest_paced(req, &aim.text, aim.pacing)
    })
    .map(|((), report)| KeyRoute::Foreground(report))
}

/// Terminals expose an editable text area that AT-SPI `insertText` would aim
/// at, but the write never reaches the pty, so the user sees "type
/// acknowledged but nothing appeared". The pty master comes first: it skips
/// the X event queue entirely. Key events follow if it can't be found.
async fn into_terminal(call: &Call, mut aim: Aim) -> Result<DeliveryOutcome, Refusal> {
    let (delivery, cursor_id, budget) = (call.delivery, cursor::key(call), aim.budget());
    let chars = aim.text.chars().count();
    // The keys go to the window's own focus, which is its screen.
    aim.keyboard.element = None;
    let sent = spawn_blocking_bounded("type_text terminal", budget, move |req| {
        let Keyboard { pid, xid, .. } = aim.keyboard;
        if inject_terminal_input(pid, xid, &aim.text)? {
            return Ok(Some(KeyRoute::Terminal));
        }
        if delivery.is_foreground() {
            return xtest_typing(req, &aim).map(Some);
        }
        background_text_route(req, &cursor_id, &aim)
    });
    typed(worked(sent.await)?, delivery, chars)
}

/// Foreground means the caller explicitly permits activation: behave like
/// a user. Activate the window and confirm it holds the input focus,
/// GrabFocus the indexed element when one was given, then type REAL key
/// events via XTest. The AT-SPI EditableText probes of the background are
/// skipped on purpose: on large trees (LibreOffice) they stall for the full bus
/// timeout, Chromium/WebKitGTK echo them without the renderer seeing the
/// input, and for a spreadsheet cell / canvas they would target the
/// wrong widget anyway. The whole transaction is deadline-bounded.
async fn x11_foreground_text(aim: Aim) -> Result<DeliveryOutcome, Refusal> {
    let (index, budget) = (aim.keyboard.index(), aim.budget());
    let sent = spawn_blocking_bounded("foreground type_text", budget, move |req| {
        xtest_typing(req, &aim)
    });
    let sent = sent.await.map_err(Refusal::task)?;
    let route = sent.map_err(|error| element_refusal("type_text", index, error))?;
    Ok(route.outcome(DeliveryMode::Foreground))
}

/// Focus-free text for a window that is no terminal and no named element.
async fn x11_background_text(call: &Call, aim: Aim) -> Result<DeliveryOutcome, Refusal> {
    let (delivery, pid, xid) = (call.delivery, aim.keyboard.pid, aim.keyboard.xid);
    let (cursor_id, budget) = (cursor::key(call), aim.budget());
    let chars = aim.text.chars().count();
    let aim = std::sync::Arc::new(aim);
    // With a focus-free real keyboard available, type where the widget
    // focus is — exactly what a physical keyboard does after the click that
    // focused the field. The blind AT-SPI editable search below can pick a
    // different editable of the app (it "succeeded" into GIMP's wrong entry
    // and VS Code's search box); it stays as the fallback for hosts without
    // the MPX route.
    if real_keyboard_input_available() {
        let (id, aim) = (cursor_id.clone(), aim.clone());
        let sent = spawn_blocking_bounded("background type_text", budget, move |req| {
            background_text_route(req, &id, &aim)
        });
        if let Some(route) = worked(sent.await)? {
            return typed(Some(route), delivery, chars);
        }
    }

    // Prefer the focused widget — the element the user just clicked. If a
    // NON-editable input holds keyboard focus (a spreadsheet cell, a
    // canvas), the focus-free AT-SPI editable search below would
    // grab the wrong field (e.g. gnumeric's name box instead of the selected
    // cell). Real key events aimed at this window are the only thing that
    // types there; terminals take the pty. A focused *editable* or nothing
    // focused falls through to the AT-SPI-first flow.
    let focus = spawn_blocking(move || crate::atspi::focused_is_editable(pid).ok().flatten());
    if focus.await.ok().flatten() == Some(false) {
        let (id, aim) = (cursor_id.clone(), aim.clone());
        let sent = spawn_blocking_bounded("background type_text", budget, move |req| {
            if inject_terminal_input(pid, xid, &aim.text)? {
                return Ok(Some(KeyRoute::Terminal));
            }
            background_text_route(req, &id, &aim)
        });
        return typed(worked(sent.await)?, delivery, chars);
    }

    // Try AT-SPI EditableText first (focus-free, works for Qt6/GTK4).
    let source = aim.clone();
    let write =
        move |req: Request<'_>| crate::atspi::type_into_editable_target(req, pid, &source.text);
    let write_budget = text_typing_budget(&aim.text);
    let (written, guard) =
        atspi_write("type_text", write_budget, delivery, pid, xid, write).await?;
    match written {
        Ok(written) => {
            let sent = read_back(pid, None, written, &aim.text, false).await;
            return Ok(with_focus_guard(sent, guard.as_ref()));
        }
        Err(error) if crate::atspi::input_may_have_landed(&error) => {
            return Err(text_may_have_landed(&error));
        }
        // No editable exposed. Qt5 doesn't expose widgets when unfocused.
        Err(_) => {}
    }
    let source = aim.clone();
    let qt5 = spawn_blocking_bounded("Qt5 type_text", budget, move |req| {
        qt5_write(req, pid, xid, &source.text)
    });
    if let Ok(Ok(written)) = qt5.await {
        let sent = synthetic_focus_write_result(written, |(chromium_embedder, verdict)| {
            let ctx = AxTypeContext {
                chromium_embedder,
                element_index: None,
                foreground: false,
            };
            type_text_verdict_result(ctx, verdict)
        });
        if let Some(result) = sent {
            return result;
        }
    }

    // Last, the routes for a toolkit with no writable editable.
    let source = aim.clone();
    let sent = spawn_blocking_bounded("type_text", budget, move |req| {
        last_text_route(req, &cursor_id, &source)
    });
    let sent = sent.await.map_err(Refusal::task)?.map_err(|error| {
        if crate::atspi::input_may_have_landed(&error) {
            text_may_have_landed(&error)
        } else {
            input_refusal(error)
        }
    })?;
    match sent {
        LastText::Written(written) => Ok(read_back(pid, None, written, &aim.text, false).await),
        LastText::Keys(route) => typed(route, delivery, chars),
    }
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
) -> anyhow::Result<SyntheticFocusWrite<(bool, ReadbackVerdict)>> {
    if !is_qt5_process(pid) {
        anyhow::bail!("not a Qt5 process; synthetic-FocusIn bridge workaround skipped");
    }
    write_with_synthetic_focus(
        || {
            crate::input::send_focus_in(req, xid)?;
            crate::input::settle_client(xid, Duration::from_millis(100));
            Ok(())
        },
        // Try AT-SPI again now that widgets should be exposed, and
        // read back while synthetic focus still keeps them exposed.
        || {
            let written = crate::atspi::type_into_editable_target(req, pid, text)?;
            Ok(accessible_verdict(pid, &written, text))
        },
        || crate::input::send_focus_out(req, xid),
    )
}

enum LastText {
    Written(WrittenEditable),
    Keys(Option<KeyRoute>),
}

fn last_text_route(req: Request<'_>, cursor_id: &str, aim: &Aim) -> anyhow::Result<LastText> {
    let Keyboard { pid, xid, .. } = aim.keyboard;
    // Terminals: write to the pty master (focus-free, below the toolkit).
    if inject_terminal_input(pid, xid, &aim.text)? {
        return Ok(LastText::Keys(Some(KeyRoute::Terminal)));
    }
    // GUI apps: X11 only routes keystrokes to the *focused* toplevel's
    // focused widget, so background XSendEvent typing doesn't land. Fill
    // the editable field via AT-SPI instead — focus-free and toolkit-
    // agnostic.
    match crate::atspi::insert_text_target(req, pid, &aim.text) {
        Ok(Some(written)) => return Ok(LastText::Written(written)),
        // Sent and failed: Tk send or key events would type it twice.
        Err(error) if crate::atspi::input_may_have_landed(&error) => return Err(error),
        _ => {}
    }
    // Tk apps have no AT-SPI bridge and take Tk's `send` command.
    if crate::input::inject_tk_send(&aim.text).unwrap_or(false) {
        return Ok(LastText::Keys(Some(KeyRoute::Synthetic)));
    }
    background_text_route(req, cursor_id, aim).map(LastText::Keys)
}

/// Background text delivery through the XI2 virtual master keyboard. `None`
/// when the host has no such route (Xvfb, no `/dev/uinput`); a uinput
/// permission error propagates so the tool can attach the operator hint.
fn background_text_route(
    req: Request<'_>,
    cursor_id: &str,
    aim: &Aim,
) -> anyhow::Result<Option<KeyRoute>> {
    if !real_keyboard_input_available() {
        return Ok(None);
    }
    let Keyboard { pid, xid, .. } = aim.keyboard;
    match guarded(req, Some(pid), || {
        background_virtual_text(req, cursor_id, pid, xid, &aim.text, aim.pacing)
    }) {
        Ok((mut report, guard)) => {
            report.focus_guard = guard;
            Ok(Some(KeyRoute::Mpx(Box::new(report))))
        }
        Err(error) if crate::input::is_uinput_unavailable(&error) => Err(error),
        Err(error) if is_popup_keyboard_grab(&error) => Err(error),
        Err(error) => {
            tracing::warn!(pid, "MPX keyboard text delivery failed: {error}");
            Err(error.context("virtual master keyboard delivery failed"))
        }
    }
}

/// What the keys of a text came to. `None` is no keyboard for the background.
fn typed(
    route: Option<KeyRoute>,
    delivery: DeliveryMode,
    chars: usize,
) -> Result<DeliveryOutcome, Refusal> {
    let route = route.ok_or_else(reach::no_background_keyboard)?;
    let sent = route.outcome(delivery);
    let KeyRoute::Mpx(report) = &route else {
        return Ok(sent);
    };
    // A window that opened or closed says nothing of the text itself.
    let landed = report.virtual_focus_held && report.delivery_confirmed;
    let sent = sent.effect(if landed {
        ActionEffect::Unverifiable
    } else {
        ActionEffect::SuspectedNoop
    });
    all_typed(sent, report, chars)
}

/// Text with skipped characters is not the text the caller asked for, so it
/// is an error.
fn all_typed(
    sent: DeliveryOutcome,
    report: &KeyboardDeliveryReport,
    chars: usize,
) -> Result<DeliveryOutcome, Refusal> {
    let skipped = &report.skipped_characters;
    if skipped.is_empty() {
        return Ok(sent);
    }
    let refusal: Refusal = InputFault::TextSkipped {
        chars,
        skipped: skipped.iter().collect(),
        effect: sent.record.effect,
    }
    .into();
    Err(refusal.after(sent.record))
}

#[cfg(test)]
#[test]
fn text_with_skipped_characters_is_an_error() {
    let typed_with = |skipped_characters: Vec<char>| {
        let report = KeyboardDeliveryReport {
            virtual_focus_held: true,
            delivery_confirmed: true,
            skipped_characters,
            focus_guard: None,
            grab_popup: None,
        };
        let route = KeyRoute::Mpx(Box::new(report));
        typed(Some(route), DeliveryMode::BackgroundPreferred, 2)
    };
    assert!(typed_with(Vec::new()).is_ok());
    let refusal = typed_with(vec!['約']).unwrap_err();
    let Some(InputFault::TextSkipped {
        skipped, effect, ..
    }) = refusal.fault()
    else {
        panic!("{refusal:?}");
    };
    assert_eq!(skipped, "約");
    assert_eq!(*effect, ActionEffect::Unverifiable);
}

/// What the Qt5 synthetic-focus workaround did: the AT-SPI write's own
/// outcome, and the error of the FocusOut sent after it, if any.
struct SyntheticFocusWrite<T = ()> {
    write: anyhow::Result<T>,
    focus_out: Option<anyhow::Error>,
}

/// Send FocusIn (Qt5 exposes its widget tree only to a focused window), which
/// returns once the app has handled it, write, then FocusOut. A failed
/// FocusOut is kept beside the write's outcome instead of replacing it: the
/// write may already have landed.
fn write_with_synthetic_focus<T>(
    focus_in: impl FnOnce() -> anyhow::Result<()>,
    write: impl FnOnce() -> anyhow::Result<T>,
    focus_out: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<SyntheticFocusWrite<T>> {
    focus_in()?;
    let write = write();
    let focus_out = focus_out().err();
    Ok(SyntheticFocusWrite { write, focus_out })
}

/// The result of a synthetic-focus write, or `None` when nothing was written
/// and the caller may try its next route. A write that landed or may have
/// landed ends the call; a failed FocusOut is a warning on that result.
fn synthetic_focus_write_result<T>(
    written: SyntheticFocusWrite<T>,
    delivered: impl FnOnce(T) -> DeliveryOutcome,
) -> Option<Result<DeliveryOutcome, Refusal>> {
    let warning = written.focus_out.map(|error| {
        format!(
            "the synthetic FocusOut sent after the write failed ({error:#}), so the \
            window may still act as focused"
        )
    });
    let result = match written.write {
        Ok(value) => Ok(delivered(value)),
        Err(error) if crate::atspi::input_may_have_landed(&error) => {
            Err(text_may_have_landed(&error))
        }
        Err(_) => return None,
    };
    Some(cautioned(result, warning.map(Caution::Cleanup)))
}

#[cfg(test)]
#[test]
fn a_failed_focus_out_never_hides_a_write_that_was_sent() {
    use cua_driver_core::{action_record::ActualDelivery, os_backend::Note};
    let failing_focus_out = || Err(anyhow::anyhow!("X11 connection lost"));
    let attempt = |write: anyhow::Result<()>| {
        let written = write_with_synthetic_focus(|| Ok(()), || write, failing_focus_out)
            .expect("the FocusOut error is kept beside the write, not returned");
        assert!(written.focus_out.is_some());
        synthetic_focus_write_result(written, |()| {
            let mode = ActualDelivery::Background;
            DeliveryOutcome::sent(ActionTransport::LinuxAtSpiValue, mode)
        })
    };
    let warned = |caution: Option<&Caution>| {
        let Some(Caution::Cleanup(warning)) = caution else {
            panic!("{caution:?}");
        };
        assert!(warning.contains("the synthetic FocusOut"), "{warning}");
        assert!(warning.contains("X11 connection lost"), "{warning}");
    };

    // Delivered: still a success, so the caller never writes again.
    let delivered = attempt(Ok(())).expect("a delivered write ends the call");
    let notes = delivered.unwrap().notes;
    let [Note::Caution(caution)] = notes.as_slice() else {
        panic!("{notes:?}");
    };
    warned(Some(caution));

    // Sent and failed: still the unknown outcome, never a plain X11 error.
    let sent = anyhow::Error::new(crate::atspi::InputMayHaveLanded(
        "EditableText.InsertText did not answer in time".into(),
    ));
    let unknown = attempt(Err(sent)).expect("input that may have landed ends the call");
    let Err(Refusal::Input(lost)) = unknown else {
        panic!("{unknown:?}");
    };
    assert!(matches!(lost.fault, InputFault::Lost { .. }));
    warned(lost.caution.as_ref());

    // Nothing written: the next route may run.
    assert!(attempt(Err(anyhow::anyhow!("no editable exposed"))).is_none());
}

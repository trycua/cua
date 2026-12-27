// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `click`: a button press on an element or at a pixel.

use super::{
    backend::Native,
    dialog,
    target::{
        background_guard, input_window, pin_overlay_above, refuse_blocked_window,
        refuse_covered_control, refuse_enabled_read, refuse_if_disabled, refuse_minimized,
        resolve_cursor_key, resolve_onscreen_point_with_scroll, scrolled_into_view, silent,
        PixelTarget,
    },
};
use crate::capture_admission::{round_action_point, WindowsCaptureTarget};
use crate::foreground_error::foreground_input_error;
use crate::input::{delivery, inject_click_screen, mouse, NoActivateGuard};
use crate::uia::{
    click::{
        action_needs_uia, click_control, click_pattern_order, click_uses_patterns,
        explicit_action_pattern, multi_invoke, ClickPattern, PatternAction,
    },
    snapshot::{RetainedElement, SnapshotKind},
    windows_enum::{self, PointInvokeOutcome, PATTERN_ACTION_TIMEOUT},
};
use async_trait::async_trait;
use cua_driver_core::{
    action_record::{ActionAttempt, ActionFallback, ActionTransport, ActualDelivery},
    desktop_state::spawn_blocking,
    element_token::ResolvedElement,
    os_backend::{
        BadArgument, Click, DeliveryOutcome, Event, Input, InputFault, NoBackground, Note, Perform,
        Refusal, Silent, Unreachable,
    },
};
use windows::Win32::UI::Accessibility::UIA_ButtonControlTypeId;

pub(crate) struct Aim {
    hwnd: u64,
    at: At,
    /// Keeps the window from activating until a background click is done.
    _guard: Option<NoActivateGuard>,
}

enum At {
    Pixel(PixelTarget),
    /// An element, and where on the screen it was observed.
    Element(On, (i32, i32)),
}

/// An element and the window it is in.
#[derive(Clone)]
struct On {
    pid: u32,
    hwnd: u64,
    index: usize,
    element: RetainedElement,
    /// An opening dialog can finish animating after the snapshot. This
    /// button's enabled state and center are read together after the glide.
    live: bool,
}

#[async_trait]
impl Perform<Click> for Native {
    type Aim = Aim;

    async fn on_screen(&self, input: Input<Self, Click>) -> Result<DeliveryOutcome, Refusal> {
        let (x, y) = input.point.unwrap_or_default();
        let admitted = self.admit(&input, WindowsCaptureTarget::PrimaryDesktop)?;
        let at @ (sx, sy) = admitted.unwrap_or((x as i32, y as i32));

        // Resolve the application window before moving the agent cursor.
        // WindowFromPoint can return a transparent layered overlay, and the
        // cursor overlay is about to occupy this exact screen point.
        let hwnd = mouse::window_root_at_point(sx, sy)?;

        // Animate the agent cursor to the screen point, then click.
        let cursor = resolve_cursor_key(&input.call);
        self.state
            .cursor_registry
            .aim(&cursor, sx.into(), sy.into());
        self.pulse(&input, at);

        // Click the HWND that owned the pixel before the driver overlay
        // moved there. The desktop SendInput path keeps the UIPI check but
        // does not activate or restack the window: Windows routes the point
        // and owns any focus change, as it does for a physical click.
        send_input(
            hwnd,
            at,
            input.action,
            mouse::send_click_synthesized_desktop_mods,
        )
        .await?;
        let closed = crate::win32::window_closed_or_hidden(hwnd).then_some(Note::ClosedWindow);
        let sent = DeliveryOutcome::untargeted(ActionTransport::WindowsSendInput);
        Ok(sent.at(sx.into(), sy.into()).noted(closed))
    }

    async fn aim(&self, input: &Input<Self, Click>) -> Result<Aim, Refusal> {
        let background = input.call.delivery.is_background();
        let element = match &input.element {
            ResolvedElement::Element { element, .. } => Some(element),
            ResolvedElement::None => None,
        };
        let live = element.is_some_and(|element| {
            background
                && plain(&input.action)
                && explicit(&input.action).is_none()
                && !element.read_while_minimized
                && element.cached_control_type() == Some(UIA_ButtonControlTypeId)
                && input
                    .window_id
                    .is_some_and(crate::input::is_chromium_target_window)
        });
        if !live {
            refuse_if_disabled(input.pid, input.window_id, element, "click").await?;
        }
        if background && !input.action.modifiers.is_empty() {
            let event = Event::Click;
            return Err(NoBackground::Modifiers { event }.into());
        }
        let hwnd = input_window(input.pid, input.window_id).await?;
        let admitted = if input.call.capture_id.is_none() {
            None
        } else if element.is_some() || input.point.is_none() || input.window_id.is_none() {
            return Err(capture_refused(anyhow::anyhow!(
                "capture_id requires x, y, and an exact window_id; element actions are not \
                 capture-bound"
            )));
        } else {
            let (pid, window_id) = (input.pid, hwnd);
            self.admit(input, WindowsCaptureTarget::Window { pid, window_id })?
        };

        // Arm this only after capture admission so stale or mismatched IDs have
        // no native side effect before the click is refused.
        let guard = background_guard(input.window_id, background).await?;
        let at = match input.index().zip(element) {
            Some((index, element)) => {
                let on = On {
                    pid: input.pid,
                    hwnd,
                    index,
                    element: element.clone(),
                    live,
                };
                let point = on.point(&input.action)?;
                At::Element(on, point)
            }
            None => {
                let point = match admitted {
                    Some((x, y)) => super::target::bitmap_to_screen(hwnd, x, y),
                    None => {
                        let point = input.point.unwrap_or_default();
                        self.window_point(&input.call, input.pid, hwnd, point)?
                    }
                };
                At::Pixel(PixelTarget::bind(input.pid, hwnd, point)?)
            }
        };
        Ok(Aim {
            hwnd,
            at,
            _guard: guard,
        })
    }

    async fn show(&self, input: &Input<Self, Click>, aim: &Aim) {
        let (x, y) = match &aim.at {
            At::Pixel(target) => target.at,
            At::Element(_, point) => *point,
        };
        let cursor = resolve_cursor_key(&input.call);
        pin_overlay_above(&cursor, aim.hwnd);
        self.state.cursor_registry.aim(&cursor, x.into(), y.into());
    }

    async fn behind(
        &self,
        input: Input<Self, Click>,
        aim: Aim,
    ) -> Result<DeliveryOutcome, Refusal> {
        let hwnd = aim.hwnd;
        let (on, point) = match aim.at {
            At::Pixel(target) => {
                target.recheck(input.pid, hwnd)?;
                self.pulse(&input, target.at);
                return click_pixel(hwnd, target.at, input.action).await;
            }
            At::Element(on, point) => (on, point),
        };
        on.refuse_blocked()?;
        if on.element.kind == SnapshotKind::Msaa {
            self.pulse(&input, point);
            let send = mouse::send_click_synthesized_mods;
            send_input(hwnd, point, input.action, send).await?;
            return Ok(msaa(ActualDelivery::Background, point));
        }
        // Use the live center for both the pulse and the post.
        let point = if on.live {
            on.live_center(point, &input.action).await?
        } else {
            point
        };
        self.pulse(&input, point);
        let mode = ActualDelivery::Background;
        if let Some(done) = on.run_explicit(&input.action, point, mode).await? {
            return Ok(done);
        }
        click_element(on, point, input.action).await
    }

    /// Real input at the element or the pixel. The caller explicitly chose
    /// foreground delivery; UIA Invoke would be background-safe (which they
    /// rejected) and might fail on elements that don't support InvokePattern
    /// anyway.
    async fn in_front(
        &self,
        input: Input<Self, Click>,
        aim: Aim,
    ) -> Result<DeliveryOutcome, Refusal> {
        let hwnd = aim.hwnd;
        let mode = ActualDelivery::Foreground;
        let send = mouse::send_click_synthesized_active_mods;
        let sent = |(x, y): (i32, i32)| {
            DeliveryOutcome::sent(ActionTransport::WindowsSendInput, mode).at(x.into(), y.into())
        };
        let (on, point) = match aim.at {
            At::Pixel(target) => {
                target.recheck(input.pid, hwnd)?;
                self.pulse(&input, target.at);
                send_input(hwnd, target.at, input.action, send).await?;
                return Ok(sent(target.at));
            }
            At::Element(on, point) => (on, point),
        };
        on.refuse_blocked()?;
        self.pulse(&input, point);
        if on.element.kind == SnapshotKind::Msaa {
            send_input(hwnd, point, input.action, send).await?;
            return Ok(msaa(mode, point));
        }
        if let Some(done) = on.run_explicit(&input.action, point, mode).await? {
            return Ok(done);
        }
        // If the element is off-screen, scroll it into view and re-resolve so the
        // tap doesn't land on the taskbar, else keep the clean failure.
        // Modified selection needs one stronger preflight: some WPF
        // ScrollViewers report a clipped item as on-screen because its
        // stale rectangle is still inside the outer HWND. Ask the item
        // to scroll itself into view before trusting that rectangle.
        let mut aimed = point;
        if !input.action.modifiers.is_empty() {
            let scrolled = windows_enum::scroll_into_view_bounded(hwnd, &on.element);
            aimed = scrolled_into_view(scrolled, on.index, "click")?.unwrap_or(point);
        }
        let aimed = on.onscreen(aimed, "a foreground click")?;
        if aimed != point {
            on.record_moved_aim(&input.action, aimed);
        }
        refuse_covered_control(hwnd, on.index, Some(&on.element), aimed)?;
        send_input(hwnd, aimed, input.action, send).await?;
        Ok(sent(aimed))
    }
}

impl Native {
    fn pulse(&self, input: &Input<Self, Click>, (x, y): (i32, i32)) {
        let cursor = resolve_cursor_key(&input.call);
        self.state
            .cursor_registry
            .click(&cursor, x.into(), y.into());
    }

    /// The point in the frame of the live target, for a call that names the
    /// capture it was read from.
    fn admit(
        &self,
        input: &Input<Self, Click>,
        target: WindowsCaptureTarget,
    ) -> Result<Option<(i32, i32)>, Refusal> {
        let (x, y) = input.point.unwrap_or_default();
        let Some(bridge) = self.state.capture_bridge.as_ref() else {
            if input.call.capture_id.is_none() {
                return Ok(None);
            }
            return Err(capture_refused(anyhow::anyhow!(
                "capture service is unavailable"
            )));
        };
        bridge
            .admit_click(&input.call, target, x, y)
            .and_then(|admitted| admitted.map(|(x, y)| round_action_point(x, y)).transpose())
            .map_err(capture_refused)
    }
}

fn capture_refused(error: anyhow::Error) -> Refusal {
    InputFault::capture(&error).into()
}

fn plain(action: &Click) -> bool {
    action.modifiers.is_empty() && action.count == 1 && action.button == "left"
}

/// The pattern behind an `action` that names one of the actions exposed in the
/// accessibility tree. On an MSAA BUTTONDROPDOWN, `"expand"` clicks the
/// right-edge (dropdown arrow half) instead of the center (press half).
fn explicit(action: &Click) -> Option<ClickPattern> {
    explicit_action_pattern(&action.action, plain(action))
}

/// A click at a screen point: window, x, y, count, button and modifiers.
type Send = fn(u64, i32, i32, usize, &str, &[&str]) -> anyhow::Result<()>;

/// Send real input to `hwnd` off the async runtime.
async fn send_input(
    hwnd: u64,
    (x, y): (i32, i32),
    action: Click,
    send: Send,
) -> Result<(), Refusal> {
    let sent = spawn_blocking(move || {
        let modifiers: Vec<&str> = action.modifiers.iter().map(String::as_str).collect();
        send(hwnd, x, y, action.count, &action.button, &modifiers)
    });
    sent.await
        .map_err(Refusal::task)?
        .map_err(|error| foreground_input_error(error, hwnd))
}

/// Real input on an MSAA element, for SAL/VCL targets. We DO NOT call
/// `accDoDefaultAction` here because LO's MSAA impl applies the change
/// asynchronously and returns S_OK either way, so the visible behavior is the
/// same as a center click.
fn msaa(mode: ActualDelivery, (x, y): (i32, i32)) -> DeliveryOutcome {
    DeliveryOutcome::sent(ActionTransport::WindowsMsaaAction, mode).at(x.into(), y.into())
}

fn did_not_answer(index: usize, what: &str) -> Refusal {
    let within = PATTERN_ACTION_TIMEOUT.as_secs();
    let detail = format!("the UIA provider of element [{index}] did not {what} within {within}s");
    silent("click", Silent::Read { detail })
}

impl On {
    /// Where to click: the center captured at walk time (no COM call needed).
    ///
    /// NB: the off-screen guard is applied per-delivery-path (the
    /// foreground SendInput tap and the background coordinate injection),
    /// NOT here — a background UIA Invoke fires the element's handler
    /// regardless of whether the element is scrolled into view, so a broad
    /// guard would wrongly block legitimate actions like opening a modal
    /// from an off-screen button.
    ///
    /// For MSAA elements, by role:
    ///   - `action:"expand"` on BUTTONDROPDOWN → the cached rect's right-edge
    ///     (the dropdown arrow half). Opens the picker (e.g. LO Writer Font
    ///     Color → SALTMPSUBFRAME).
    ///   - default action / `"invoke"` → the center (matches
    ///     `accDoDefaultAction` semantics for VCL controls and works through
    ///     delivery_mode:"foreground").
    fn point(&self, action: &Click) -> Result<(i32, i32), Refusal> {
        const ROLE_BUTTONDROPDOWN: i32 = 0x38;
        const ROLE_BUTTONMENU: i32 = 0x39;
        const ROLE_BUTTONDROPDOWNGRID: i32 = 0x3A;
        const ROLE_SPLITBUTTON: i32 = 0x3E;
        let element = &self.element;
        if element.kind != SnapshotKind::Msaa {
            return Ok(element.center);
        }
        let unavailable = |why: String| BadArgument::ElementAction {
            index: self.index,
            action: action.action.clone(),
            why,
        };
        if action_needs_uia(&action.action, plain(action)) {
            return Err(unavailable("it needs a UIA element, and this one is MSAA".into()).into());
        }
        let point = if action.action != "expand" {
            element.center
        } else if !matches!(
            element.msaa_role,
            Some(
                ROLE_BUTTONDROPDOWN | ROLE_BUTTONMENU | ROLE_BUTTONDROPDOWNGRID | ROLE_SPLITBUTTON
            )
        ) {
            let role = element.msaa_role;
            return Err(unavailable(format!(
                "its MSAA role ({role:?}) is not a dropdown button; use action:\"invoke\" or omit \
                 the action"
            ))
            .into());
        } else if let Some((_, top, right, bottom)) = element.rect {
            // Right-edge of the SplitButton — the dropdown arrow half.
            // -4 puts the click safely inside the arrow region for the
            // typical ~12-16 px arrow width VCL uses.
            (right - 4, (top + bottom) / 2)
        } else {
            return Err(unavailable(
                "its MSAA element has no known bounds; read the window again".into(),
            )
            .into());
        };
        if element.read_while_minimized {
            self.onscreen(point, "clicking")?;
        }
        Ok(point)
    }

    fn refuse_blocked(&self) -> Result<(), Refusal> {
        refuse_blocked_window(self.pid, self.hwnd, Some(&self.element), "click")
    }

    fn onscreen(&self, point: (i32, i32), verb: &'static str) -> Result<(i32, i32), Refusal> {
        let element = Some(&self.element);
        resolve_onscreen_point_with_scroll(element, self.hwnd, self.index, point, "click", verb)
    }

    /// The recorder already photographed the point the call named. When
    /// scrolling moved it, show where the input lands instead.
    fn record_moved_aim(&self, action: &Click, (x, y): (i32, i32)) {
        if let Some(recorded) = &action.recorded {
            recorded.capture(self.hwnd, i64::from(self.pid), || {
                crate::capture::screenshot_window_click_target(self.hwnd, x, y)
            });
        }
    }

    async fn live_center(
        &self,
        observed: (i32, i32),
        action: &Click,
    ) -> Result<(i32, i32), Refusal> {
        let on = self.clone();
        let read = spawn_blocking(move || {
            windows_enum::enabled_center_bounded(on.pid, on.hwnd, &on.element)
        });
        let read = read.await.unwrap_or(Err(()));
        let center = read.as_ref().ok().and_then(|(_, center)| *center);
        let target = (self.pid, Some(self.hwnd));
        refuse_enabled_read(read.map(|(enabled, _)| enabled), true, target, "click")?;
        let Some(live) = center else {
            let why = Unreachable::OutOfView {
                index: self.index,
                at: observed,
                verb: "clicking",
            };
            return Err(InputFault::Element { tool: "click", why }.into());
        };
        if live != observed {
            self.record_moved_aim(action, live);
        }
        Ok(live)
    }

    /// An explicit accessibility action is a semantic request, not a
    /// pixel gesture hint. Route it through the element's UIA pattern
    /// even when foreground delivery was allowed; this reliably opens
    /// WPF/WinUI menus and tree nodes whose visual click target is
    /// transient or scroll-adjusted. `None` when the action is an ordinary
    /// click.
    async fn run_explicit(
        &self,
        action: &Click,
        (x, y): (i32, i32),
        mode: ActualDelivery,
    ) -> Result<Option<DeliveryOutcome>, Refusal> {
        let Some(pattern) = explicit(action) else {
            return Ok(None);
        };
        let (element, hwnd) = (self.element.clone(), self.hwnd);
        let (name, transport, outcome) = spawn_blocking(move || pattern.run(element, hwnd))
            .await
            .map_err(Refusal::task)?;
        let index = self.index;
        let still_running = match outcome {
            PatternAction::Done => None,
            PatternAction::HandlerRunning => Some(Note::StillRunning),
            // `win32_fallback_action` advertises select on native radio
            // buttons without the pattern; the click selects them.
            PatternAction::Unsupported if action.action == "select" && self.is_native_radio() => {
                // The UIA call can outlive the original owner state.
                refuse_blocked_window(self.pid, self.hwnd, None, "click")?;
                return Ok(None);
            }
            PatternAction::Unsupported => {
                return Err(BadArgument::ElementAction {
                    index,
                    action: action.action.clone(),
                    why: format!("it does not support UIA {name}, or no longer exists"),
                }
                .into());
            }
            PatternAction::Failed(error) => {
                return Err(Refusal::failed(format!(
                    "UIA {name} on [{index}] failed: {error}"
                )));
            }
            PatternAction::NoResponse => {
                return Err(did_not_answer(index, &format!("answer a {name} request")));
            }
        };
        let done = DeliveryOutcome::sent(transport, mode)
            .by(format!("UIA {name}"))
            .at(x.into(), y.into());
        Ok(Some(done.noted(still_running)))
    }

    fn is_native_radio(&self) -> bool {
        self.element
            .cached_native_window_handle()
            .is_some_and(|handle| {
                !crate::win32::windows::window_closed_or_hidden(handle)
                    && crate::uia::inspect_win32_control_role(handle as isize)
                        == Some("RadioButton")
            })
    }

    /// Click through the first UIA pattern that succeeds, in
    /// `click_pattern_order` for the control type. `None` means no pattern
    /// performed the click.
    ///
    /// Each call is wrapped in the UWP foreground-steal bypass. PR #1699's WinUI3
    /// control parity tests surfaced these pattern-dispatch gaps: PostMessage does
    /// not reach WinUI3 CheckBox / RadioButton / ComboBox handlers (CoreInput
    /// dispatcher).
    ///
    /// Each call runs on its own thread with a deadline. Invoke runs the app's
    /// handler before it returns, so a button that opens a modal dialog would
    /// otherwise hold the click until the dialog closed. Each worker holds its own
    /// retained reference, so the element outlives a call still running when the
    /// click returns.
    fn run_patterns(
        &self,
        (x, y): (i32, i32),
        dialog: bool,
        failed_calls: &mut Vec<ActionTransport>,
    ) -> Result<Option<DeliveryOutcome>, Refusal> {
        let (control_type, button) = click_control(self.element.clone(), dialog)
            .ok_or_else(|| did_not_answer(self.index, "report its control type"))?;
        if let Some(target) = button {
            dialog::prepare_button(&self.element, self.hwnd, self.pid, target).map_err(
                |error| NoBackground::DialogButton {
                    reason: error.to_string(),
                },
            )?;
        }
        for pattern in click_pattern_order(control_type) {
            let (name, transport, outcome) = pattern.run(self.element.clone(), self.hwnd);
            let still_running = match outcome {
                PatternAction::Unsupported => continue,
                PatternAction::Failed(error) => {
                    let index = self.index;
                    tracing::debug!(target: "click", "UIA {name} on [{index}]: {error}, trying the next pattern");
                    failed_calls.push(transport);
                    continue;
                }
                PatternAction::NoResponse => {
                    let refusal = did_not_answer(self.index, &format!("answer a {name} request"));
                    return Err(after_failed_calls(refusal, failed_calls, self.index, false));
                }
                PatternAction::Done => None,
                PatternAction::HandlerRunning => Some(Note::StillRunning),
            };
            let done = background_click(transport, failed_calls)
                .by(format!("UIA {name}"))
                .at(x.into(), y.into());
            return Ok(Some(done.noted(still_running)));
        }
        Ok(None)
    }
}

/// What to say when `refusal` ends an element click after `failed_calls` to its
/// UIA patterns, any of which may still have clicked it: the effect is unknown,
/// and no other rung is offered. `sending`: the fallback input itself failed.
fn after_failed_calls(
    refusal: Refusal,
    failed_calls: &[ActionTransport],
    index: usize,
    sending: bool,
) -> Refusal {
    if failed_calls.is_empty() {
        return refusal;
    }
    NoBackground::EarlierCallFailed {
        index,
        calls: failed_calls.to_vec(),
        cause: refusal.code(),
        sending,
    }
    .into()
}

/// A background element click, with the pattern calls that failed before it.
fn background_click(
    transport: ActionTransport,
    failed_calls: &[ActionTransport],
) -> DeliveryOutcome {
    let mut sent = DeliveryOutcome::sent(transport, ActualDelivery::Background);
    for (index, attempted) in failed_calls.iter().copied().enumerate() {
        sent.record.attempts.push(ActionAttempt {
            transport: attempted,
            delivery: ActualDelivery::Background,
            detail: Some("UIA provider action returned an error".into()),
        });
        sent.record.fallbacks.push(ActionFallback {
            from: attempted,
            to: failed_calls.get(index + 1).copied().unwrap_or(transport),
            reason: "Previous UIA provider action failed".into(),
        });
    }
    sent
}

/// Clicks that can't reach a WinUI3 window (`WinUIDesktopWin32WindowClass`) in
/// the background, except one: a double-click (left) on an InvokePattern
/// element is a double UIA Invoke (lands + holds the no-foreground contract;
/// see [`multi_invoke`]).
///
/// Everything else — right/middle click, double-click without an
/// invokable element — cannot both land AND hold the
/// contract on WinUI3: UIA has no right-click analogue, the content
/// island ignores posted `WM_*BUTTON`, and the pointer injector
/// click-activates the frame. So we return the structured
/// `background_unavailable` error (the honest result — the caller can retry
/// that action with `delivery_mode:"foreground"`) instead of a silent
/// no-op that reports false success.
///
/// `None` for a single left click, which UIA Invoke already drives, and for
/// other windows.
async fn winui3_gesture(
    hwnd: u64,
    element: Option<&RetainedElement>,
    action: &Click,
) -> Option<Result<DeliveryOutcome, Refusal>> {
    let count = action.count;
    let single = count <= 1 && !matches!(action.button.as_str(), "right" | "middle");
    if single || !delivery::is_winui3_target_window(hwnd) {
        return None;
    }
    if let Some(element) = element.filter(|_| count >= 2 && action.button == "left") {
        let element = element.clone();
        let invoked = spawn_blocking(move || multi_invoke(&element, hwnd, count));
        if let Some(Ok(())) = invoked.await.ok().flatten() {
            return Some(Ok(DeliveryOutcome::sent(
                ActionTransport::WindowsTargetedInjection,
                ActualDelivery::Unknown,
            )
            .by("UIA Invoke")));
        }
    }
    Some(Err(delivery::dropped(hwnd, Event::Click)))
}

enum Plan {
    Sent(Box<DeliveryOutcome>),
    /// No pattern did it: click this point, by injection or a posted message.
    Fallback {
        point: (i32, i32),
        inject: bool,
        failed_calls: Vec<ActionTransport>,
    },
}

/// A background click on a UIA element.
async fn click_element(
    on: On,
    point: (i32, i32),
    action: Click,
) -> Result<DeliveryOutcome, Refusal> {
    let On {
        pid, hwnd, index, ..
    } = on;
    // UIA and posted-message routes can report success without a
    // user-visible effect on an iconic target. Refuse before any
    // background route selects or dispatches its transport.
    refuse_minimized(hwnd, index, "click", "clicking")?;
    if let Some(done) = winui3_gesture(hwnd, Some(&on.element), &action).await {
        return done;
    }
    let chromium = crate::input::is_chromium_target_window(hwnd);
    // Chromium's UIA Invoke raises a fully occluded renderer, while a
    // targeted PostMessage left click reaches the renderer without
    // changing foreground, z-order, or the real cursor. Keep AX for
    // target resolution and use the posted-message transport only for
    // the empirically verified single-left-click shape.
    if chromium && action.button == "left" && action.count == 1 {
        return click_page(on, point, action).await;
    }
    // Try UIA Invoke first (it works for UWP / modern XAML / web
    // content where PostMessage(WM_LBUTTONDOWN) hits the outer
    // HWND but never reaches the inner XAML/composition element).
    // Fall through to PostMessage when:
    //   - element doesn't support InvokePattern (most text inputs,
    //     non-interactive elements)
    //   - right-click (UIA's ExpandCollapse / ShowContextMenu are
    //     different patterns; keep PostMessage for now)
    //   - count > 1 (double-click semantics aren't an Invoke
    //     concept — PostMessage produces the actual WM_LBUTTONDBLCLK)
    //   - `select` with a middle button, which stays a real click
    //
    // Direct Chromium UIA Invoke can return S_OK without firing a DOM
    // event while occluded. It gets the honest coordinate actuator at
    // once: that lands while visible and reports occlusion without
    // raising the window when hidden.
    let patterns = !chromium
        && click_uses_patterns(&action.action, &action.button, action.count, plain(&action));
    let left = action.button == "left";
    let planned = on.clone();
    let plan = spawn_blocking(move || -> Result<Plan, Refusal> {
        let mut failed_calls = Vec::new();
        if patterns {
            let dialog = left && delivery::read_class_name(hwnd) == "#32770";
            if let Some(sent) = planned.run_patterns(point, dialog, &mut failed_calls)? {
                return Ok(Plan::Sent(Box::new(sent)));
            }
        }
        let inject = chromium || !delivery::posted_input_reaches(hwnd, Event::Click);
        let point = if inject || planned.element.read_while_minimized {
            planned
                .onscreen(point, "clicking")
                .map_err(|refusal| after_failed_calls(refusal, &failed_calls, index, false))?
        } else {
            point
        };
        Ok(Plan::Fallback {
            point,
            inject,
            failed_calls,
        })
    });
    let (moved, inject, failed_calls) = match plan.await.map_err(Refusal::task)?? {
        Plan::Sent(sent) => return Ok(*sent),
        Plan::Fallback {
            point,
            inject,
            failed_calls,
        } => (point, inject, failed_calls),
    };
    if moved != point {
        on.record_moved_aim(&action, moved);
    }
    // A failed pattern or a scroll can also outlive the original owner state.
    refuse_blocked_window(pid, hwnd, None, "click")
        .map_err(|refusal| after_failed_calls(refusal, &failed_calls, index, false))?;
    let transport = inject_or_post(hwnd, moved, action, inject)
        .await
        .map_err(|refusal| after_failed_calls(refusal, &failed_calls, index, true))?;
    let (x, y) = moved;
    Ok(background_click(transport, &failed_calls).at(x.into(), y.into()))
}

/// Injected or posted, without a foreground swap; the caller must verify the
/// resulting state. The point is in screen pixels, so `post_click_screen`
/// doesn't double-ClientToScreen.
async fn inject_or_post(
    hwnd: u64,
    (x, y): (i32, i32),
    action: Click,
    inject: bool,
) -> Result<ActionTransport, Refusal> {
    let Click { button, count, .. } = action;
    let sent = spawn_blocking(move || {
        if inject {
            inject_click_screen(hwnd, x, y, count, &button)
        } else {
            mouse::post_click_screen(hwnd, x, y, count, &button)
        }
    });
    match sent.await.map_err(Refusal::task)? {
        Ok(()) if inject => Ok(ActionTransport::WindowsTargetedInjection),
        Ok(()) => Ok(ActionTransport::WindowsPostMessage),
        Err(error) if inject => Err(delivery::injection_failed(hwnd, Event::Click, &error)),
        Err(error) => Err(error.into()),
    }
}

/// A single left click on an element of a Chromium window.
async fn click_page(on: On, point: (i32, i32), action: Click) -> Result<DeliveryOutcome, Refusal> {
    let On {
        pid, hwnd, index, ..
    } = on;
    // This route posts at the element center without
    // `resolve_onscreen_point_with_scroll`, so check it here.
    if on.element.read_while_minimized {
        let why = Unreachable::ReadWhileMinimized { index, at: point };
        return Err(InputFault::Element { tool: "click", why }.into());
    }
    let (x, y) = point;
    let mut failed_calls = Vec::new();
    // A posted click may not activate a background browser tab;
    // Select does. Other host items stay on the posted click:
    // Select may only highlight an address-bar suggestion.
    if on.element.is_browser_tab() {
        let tab = on.element.clone();
        let (name, transport, outcome) =
            spawn_blocking(move || ClickPattern::SelectionItem.run(tab, hwnd))
                .await
                .map_err(Refusal::task)?;
        let still_running = match outcome {
            PatternAction::Done => Some(None),
            PatternAction::HandlerRunning => Some(Some(Note::StillRunning)),
            PatternAction::Failed(_) => {
                failed_calls.push(transport);
                None
            }
            PatternAction::Unsupported | PatternAction::NoResponse => None,
        };
        if let Some(note) = still_running {
            let done = background_click(transport, &[]).by(format!("UIA {name}"));
            return Ok(done.at(x.into(), y.into()).noted(note));
        }
        // The UIA call can outlive the original owner state.
        refuse_blocked_window(pid, hwnd, None, "click")
            .map_err(|refusal| after_failed_calls(refusal, &failed_calls, index, false))?;
    }
    if on.live {
        on.refuse_blocked()?;
        refuse_covered_control(hwnd, index, Some(&on.element), point)?;
    }
    let Click { button, count, .. } = action;
    spawn_blocking(move || {
        anyhow::ensure!(
            crate::win32::window_owner_pid(hwnd) == Some(pid),
            "Click target changed. No click was sent."
        );
        mouse::post_click_screen(hwnd, x, y, count, &button)
    })
    .await
    .map_err(Refusal::task)?
    .map_err(|error| after_failed_calls(error.into(), &failed_calls, index, true))?;
    let done = background_click(ActionTransport::WindowsPostMessage, &failed_calls);
    Ok(done.at(x.into(), y.into()))
}

/// Only a completed miss permits another transport. A provider may finish an
/// activation after the deadline, so errors must not replay the click.
fn finish_pixel_uia_attempt(
    outcome: PointInvokeOutcome,
) -> Result<Option<DeliveryOutcome>, Refusal> {
    let status = match outcome {
        PointInvokeOutcome::Miss => return Ok(None),
        PointInvokeOutcome::Invoked => {
            return Ok(Some(
                DeliveryOutcome::sent(
                    ActionTransport::WindowsUiaInvoke,
                    ActualDelivery::Background,
                )
                .by("UIA Invoke"),
            ));
        }
        PointInvokeOutcome::Busy => "busy",
        PointInvokeOutcome::Timeout => "timeout",
        PointInvokeOutcome::Unavailable => "unavailable",
    };
    let status = status.into();
    Err(NoBackground::ClickUnanswered { status }.into())
}

/// A background click at a pixel is **layered**:
///
///   1. UIA hit-test in the target HWND's subtree. If the
///      deepest InvokePattern-bearing element at the point is
///      found, fire `Invoke()`. Works occluded, no focus
///      steal, and is the **only** path that lands on UWP /
///      WebView2 / DirectComposition surfaces — those route
///      input through `Windows.UI.Input`, not WM_LBUTTONDOWN.
///
///   2. If UIA completes with a miss (no Invokable element under the
///      pixel inside `hwnd`, or `hwnd` has no useful UIA
///      tree at all), fall through to
///      `PostMessage(WM_LBUTTONDOWN/UP)` against the deepest
///      child HWND at the screen point. Covers plain Win32
///      controls without UIA InvokePattern (most edit
///      fields, custom-drawn widgets, native containers) and
///      apps that don't expose UIA at all.
///
/// The combination closes the gap macOS gets for free from
/// `CGEventPostToPSN` (per-pid event routing): UIA covers
/// UWP-style targets without z-order tricks, PostMessage
/// covers plain Win32 without z-order tricks. Neither path
/// moves the OS cursor or activates the receiver.
///
/// UIA path runs only for single left/middle clicks —
/// right-click (UIA has no by-coord `ShowContextMenu`) and
/// multi-click (`Invoke()` is single-fire by definition)
/// skip directly to PostMessage.
async fn click_pixel(
    hwnd: u64,
    (x, y): (i32, i32),
    action: Click,
) -> Result<DeliveryOutcome, Refusal> {
    if let Some(done) = winui3_gesture(hwnd, None, &action).await {
        return done;
    }
    // Bypass Chromium's false-positive UIA Invoke. As on the
    // element-addressed route above, a single left click is posted, the
    // background-safe path proven against the fully occluded fixture.
    // Any other click takes the coordinate actuator, which tells visible
    // delivery from a fully occluded structured refusal.
    let single = action.count == 1;
    let inject = if crate::input::is_chromium_target_window(hwnd) {
        action.button != "left" || !single
    } else {
        if matches!(action.button.as_str(), "left" | "middle") && single {
            let outcome = spawn_blocking(move || {
                windows_enum::try_invoke_in_window_at_point(hwnd as isize, x, y)
            })
            .await
            .unwrap_or(PointInvokeOutcome::Unavailable);
            if let Some(done) = finish_pixel_uia_attempt(outcome)? {
                return Ok(done.at(x.into(), y.into()));
            }
        }
        // UIA completed with a miss or was not applicable. A surface
        // known to drop posted clicks gets one targeted injection.
        !delivery::posted_input_reaches(hwnd, Event::Click)
    };
    let transport = inject_or_post(hwnd, (x, y), action, inject).await?;
    let sent = DeliveryOutcome::sent(transport, ActualDelivery::Background);
    Ok(sent.at(x.into(), y.into()))
}

#[cfg(test)]
mod pixel_uia_attempt_tests {
    use super::{finish_pixel_uia_attempt, InputFault, NoBackground, PointInvokeOutcome};

    #[test]
    fn only_a_completed_miss_permits_another_transport() {
        let finish = finish_pixel_uia_attempt;
        assert!(finish(PointInvokeOutcome::Miss).unwrap().is_none());
        assert!(finish(PointInvokeOutcome::Invoked).unwrap().is_some());
        for (outcome, expected) in [
            (PointInvokeOutcome::Busy, "busy"),
            (PointInvokeOutcome::Timeout, "timeout"),
            (PointInvokeOutcome::Unavailable, "unavailable"),
        ] {
            let refusal = finish(outcome).unwrap_err();
            assert!(matches!(
                refusal.fault(),
                Some(InputFault::Background(NoBackground::ClickUnanswered { status }))
                    if status == expected
            ));
        }
    }
}

#[cfg(test)]
mod after_failed_calls_tests {
    use super::{
        after_failed_calls, background_click, ActionTransport, InputFault, NoBackground, Refusal,
    };

    #[test]
    fn a_refusal_before_any_pattern_call_reaches_the_caller_unchanged() {
        for sending in [false, true] {
            let refusal = super::did_not_answer(4, "answer");
            let said = refusal.to_string();
            let carried = after_failed_calls(refusal, &[], 4, sending);
            assert_eq!(carried.to_string(), said);
        }
    }

    /// The reply may not offer a retry or claim that nothing was sent: the
    /// failed call may have clicked.
    #[test]
    fn a_refusal_after_a_failed_pattern_call_has_an_unknown_effect() {
        let failed = [
            ActionTransport::WindowsUiaInvoke,
            ActionTransport::WindowsUiaToggle,
        ];
        for (refusal, code) in [
            (super::did_not_answer(4, "answer"), Some("app_unresponsive")),
            (Refusal::failed("lost"), None),
        ] {
            let carried = after_failed_calls(refusal, &failed, 4, true);
            let Some(InputFault::Background(NoBackground::EarlierCallFailed {
                calls, cause, ..
            })) = carried.fault()
            else {
                panic!("{carried}");
            };
            assert_eq!(calls, &failed);
            assert_eq!(cause.as_deref(), code);
        }
    }

    /// Point-free recording requires an empty fallback journal.
    #[test]
    fn a_click_keeps_the_pattern_calls_that_failed_before_it() {
        let (invoke, toggle, posted) = (
            ActionTransport::WindowsUiaInvoke,
            ActionTransport::WindowsUiaToggle,
            ActionTransport::WindowsPostMessage,
        );
        let record = background_click(posted, &[invoke, toggle]).record;
        assert_eq!(record.transport, posted);
        let attempts: Vec<_> = record.attempts.iter().map(|a| a.transport).collect();
        assert_eq!(attempts, [invoke, toggle]);
        let steps: Vec<_> = record.fallbacks.iter().map(|f| (f.from, f.to)).collect();
        assert_eq!(steps, [(invoke, toggle), (toggle, posted)]);

        let record = background_click(invoke, &[]).record;
        assert!(record.attempts.is_empty() && record.fallbacks.is_empty());
    }
}

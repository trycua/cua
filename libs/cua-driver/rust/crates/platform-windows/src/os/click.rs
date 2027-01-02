// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `click`: a button press on an element or at a pixel.

use super::{
    blocking, dialog, on_desktop,
    target::{bitmap_to_screen, PixelTarget, Target},
    Native,
};
use crate::focus::{Front, Fronted, Purpose};
use crate::input::{
    delivery::{self, Event},
    inject,
    mouse::{self, Press},
    NoActivateGuard,
};
use crate::uia::{
    click::{
        action_needs_uia, click_control, click_pattern_order, click_uses_patterns,
        explicit_action_pattern, multi_invoke, ClickPattern, PatternAction,
    },
    snapshot::SnapshotKind,
    windows_enum::{self, PointInvokeOutcome},
};
use cua_driver_core::os::{Button, Sent, WindowTarget};
use cua_driver_core::{
    action_record::{ActionAttempt, ActionFallback, ActionTransport, ActualDelivery},
    desktop_state::spawn_blocking,
    os::{notes, Aimed, Attempt, Click, DeliveryOutcome, Effect, Input, Refusal, RefusalCode},
};
use windows::Win32::UI::Accessibility::UIA_ButtonControlTypeId;

pub(crate) struct Aim {
    target: Target,
    /// Where on the screen the input goes. An element's point moves when it
    /// scrolls into view.
    at: (i32, i32),
    /// Without an element, the control that was at that point.
    pixel: Option<PixelTarget>,
    /// An opening dialog can finish animating after the snapshot. This
    /// button's enabled state and center are read together after the glide.
    live: bool,
    /// The UIA calls that failed, any of which may still have clicked.
    failed: Vec<ActionTransport>,
    /// Keeps the window from activating until a background click is done.
    _still: Option<NoActivateGuard>,
}

type Act = Aimed<Native, Click, Aim>;

impl Native {
    pub(super) async fn send_click(&self, input: Input<Self, Click>) -> Sent {
        if input.desktop {
            return self.click_screen(input).await;
        }
        let mut act = Aimed::prepare(self, input, Self::click_aim, Self::click_show).await?;
        if let Attempt::Done(sent) = self.control_press(&mut act).await? {
            return Ok(sent);
        }
        act.deliver(self, Self::click_front, Self::bg_pointer, Self::fg_pointer)
            .await
    }

    async fn click_screen(&self, input: Input<Self, Click>) -> Result<DeliveryOutcome, Refusal> {
        let (x, y) = input.desktop_point(self).await?;
        let at = if input.call.capture_id.is_some() && input.call.display_id() == "primary" {
            round_action_point(x, y)?
        } else {
            input.call.desktop_pixel((x, y), f64::trunc)
        };

        // Resolve the application window before moving the agent cursor.
        // WindowFromPoint can return a transparent layered overlay, and the
        // cursor overlay is about to occupy this exact screen point.
        let hwnd = mouse::window_root_at_point(at.0, at.1)?;
        self.glide(&input.call, at);
        self.pulse(&input.call, at);
        let action = input.action;
        blocking(move || mouse::click_desktop(hwnd, at, Press::from(&action))).await??;
        let closed = crate::win32::window_closed_or_hidden(hwnd);
        let sent = on_desktop();
        Ok(sent
            .at(at.0.into(), at.1.into())
            .noted(closed.then_some("The window at the point closed.")))
    }

    pub(super) async fn button_target(&self, input: Input<Self, Click>) -> Result<Button, Refusal> {
        let aim = self.click_aim(&input).await?;
        aim.recheck()?;
        // There is no persistent UIA invocation or pen contact to release.
        if !delivery::posted_input_reaches(aim.target.hwnd, Event::Click) {
            return Err(delivery::dropped(aim.target.hwnd, Event::Click));
        }
        let (x, y) = aim.at;
        let target = WindowTarget::new(aim.target.pid, aim.target.hwnd);
        let receiver = mouse::pointer_receiver(target.window.0, target.pid.0, x, y)?;
        let screen = (x.into(), y.into());
        Ok(Button::new(
            target,
            receiver,
            input.action.button,
            screen,
            screen,
        ))
    }

    async fn click_aim(&self, input: &Input<Self, Click>) -> Result<Aim, Refusal> {
        let background = input.call.delivery.is_background();
        let target = Target::of(input).await?;
        let hwnd = target.hwnd;
        let live = target.element().is_some_and(|element| {
            background
                && plain(&input.action)
                && explicit(&input.action).is_none()
                && !element.read_while_minimized
                && element.cached_control_type() == Some(UIA_ButtonControlTypeId)
                && crate::input::is_chromium_target_window(hwnd)
        });
        if !live {
            target.refuse_unready(true).await?;
        }
        if background && !input.action.modifiers.is_empty() {
            return Err(Refusal::background(
                "background clicks carry no modifier keys",
            ));
        }
        let admitted = if input.call.capture_id.is_some() {
            if target.pid != input.pid || input.window_id != Some(hwnd) {
                return Err(Refusal::capture(&anyhow::anyhow!(
                    "The verified window differs from the captured target."
                )));
            }
            let (x, y) = input.admit_pixels(self, false, &[]).await?.point();
            Some(round_action_point(x, y)?)
        } else {
            None
        };
        // Arm this only after capture admission so stale or mismatched IDs have
        // no native side effect before the click is refused.
        let still = if background {
            Some(target.hold_inactive().await?)
        } else {
            None
        };
        let (at, pixel) = if target.element.is_some() {
            let at = element_point(&target, &input.action)?;
            // An MSAA element has no other check before its window comes forward.
            let msaa = target
                .element()
                .is_some_and(|element| element.kind == SnapshotKind::Msaa);
            if !background && msaa {
                blocking(move || mouse::refuse_outside(hwnd, &[at])).await??;
            }
            (at, None)
        } else {
            let at = match admitted {
                Some((x, y)) => bitmap_to_screen(hwnd, x, y),
                None => self.window_point(input, hwnd)?,
            };
            if !background {
                blocking(move || mouse::refuse_outside(hwnd, &[at])).await??;
            }
            (at, Some(PixelTarget::bind(&target, at)?))
        };
        Ok(Aim {
            target,
            at,
            pixel,
            live,
            failed: Vec::new(),
            _still: still,
        })
    }

    async fn click_show(&self, act: &Act) {
        self.pin(&act.input.call, act.aim.target.hwnd);
        self.glide(&act.input.call, act.aim.at);
    }

    fn click_front(&self, act: &Act) -> Option<Front> {
        act.aim.target.front(Purpose::Pointer)
    }
}

impl Native {
    /// What UI Automation can do itself. An explicit `action` is a semantic
    /// request, not a pixel gesture hint, and goes through the element's
    /// pattern in both modes: this reliably opens WPF/WinUI menus and tree
    /// nodes whose visual target is transient or scroll-adjusted. Any other
    /// foreground click is real input, which the caller chose.
    async fn control_press(&self, act: &mut Act) -> Result<Attempt, Refusal> {
        let Aimed { input, aim } = act;
        let action = &input.action;
        let background = input.call.delivery.is_background();
        aim.recheck()?;
        if aim.live {
            // Use the live center for both the pulse and the post.
            aim.read_live_center(action).await?;
        }
        self.pulse(&input.call, aim.at);
        if aim.pixel.is_some() {
            return if background {
                aim.press_at_pixel(action).await
            } else {
                Ok(Attempt::Fallback)
            };
        }
        if aim.is_msaa() {
            return Ok(Attempt::Fallback);
        }
        if let done @ Attempt::Done(_) = aim.run_explicit(action, input.call.delivery).await? {
            return Ok(done);
        }
        if background {
            return aim.press_element(action).await;
        }
        // Some WPF ScrollViewers report a clipped item as on-screen, because
        // its stale rectangle is still inside the window. A modified selection
        // has to hit the item, so ask it to scroll first.
        aim.come_onscreen(!action.modifiers.is_empty(), action)
            .await?;
        Ok(Attempt::Fallback)
    }

    /// Injected or posted, without a foreground swap; the caller must verify
    /// the resulting state.
    async fn bg_pointer(&self, act: Act) -> Result<DeliveryOutcome, Refusal> {
        let Aimed { input, mut aim } = act;
        let transport = match aim.send_behind(input.action).await {
            Ok(transport) => transport,
            Err(refusal) => return Err(after_failed_calls(refusal, &aim.failed)),
        };
        let sent = background_click(transport, &aim.failed);
        Ok(sent.at(aim.at.0.into(), aim.at.1.into()))
    }

    fn fg_pointer(&self, front: &Fronted, act: &Act) -> Result<DeliveryOutcome, Refusal> {
        let Aimed { input, aim } = act;
        aim.recheck()?;
        let transport = if aim.is_msaa() {
            ActionTransport::WindowsMsaaAction
        } else {
            aim.target.refuse_covered(aim.at)?;
            ActionTransport::WindowsSendInput
        };
        mouse::click(front, aim.at, Press::from(&input.action))?;
        let sent = DeliveryOutcome::sent(transport, ActualDelivery::Foreground);
        Ok(sent.at(aim.at.0.into(), aim.at.1.into()))
    }
}

pub(crate) fn round_action_point(x: f64, y: f64) -> anyhow::Result<(i32, i32)> {
    fn round(value: f64) -> anyhow::Result<i32> {
        let rounded = value.round();
        anyhow::ensure!(
            rounded.is_finite() && rounded >= f64::from(i32::MIN) && rounded <= f64::from(i32::MAX),
            "capture action coordinate is outside the Windows pixel range"
        );
        Ok(rounded as i32)
    }
    Ok((round(x)?, round(y)?))
}
#[test]
fn admitted_centers_round_once_at_native_dispatch_boundary() {
    assert_eq!(round_action_point(10.49, -20.49).unwrap(), (10, -20));
    assert_eq!(round_action_point(10.5, -20.5).unwrap(), (11, -21));
    assert!(round_action_point(f64::NAN, 0.0).is_err());
    assert!(round_action_point(f64::from(i32::MAX) + 1.0, 0.0).is_err());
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

fn unavailable(target: &Target, action: &Click, why: impl std::fmt::Display) -> Refusal {
    let detail = format!("the element has no action {:?}: {why}", action.action);
    target.refusal(RefusalCode::InvalidArguments, detail)
}

/// Where to click an element: the center captured at walk time.
///
/// It is not checked against the screen here: a background UIA Invoke fires
/// the element's handler whether or not it is scrolled into view, so that
/// would wrongly block opening a modal from an off-screen button.
///
/// `action:"expand"` on an MSAA dropdown button goes to its right edge, the
/// arrow half (e.g. LO Writer Font Color → SALTMPSUBFRAME).
fn element_point(target: &Target, action: &Click) -> Result<(i32, i32), Refusal> {
    const ROLE_BUTTONDROPDOWN: i32 = 0x38;
    const ROLE_BUTTONMENU: i32 = 0x39;
    const ROLE_BUTTONDROPDOWNGRID: i32 = 0x3A;
    const ROLE_SPLITBUTTON: i32 = 0x3E;
    let element = target.element().expect("the call names an element");
    if element.kind != SnapshotKind::Msaa {
        return Ok(element.center);
    }
    if action_needs_uia(&action.action, plain(action)) {
        return Err(unavailable(target, action, "it is an MSAA element"));
    }
    let mut point = element.center;
    if action.action == "expand" {
        if !matches!(
            element.msaa_role,
            Some(
                ROLE_BUTTONDROPDOWN | ROLE_BUTTONMENU | ROLE_BUTTONDROPDOWNGRID | ROLE_SPLITBUTTON
            )
        ) {
            let why = format!("MSAA role {:?} is no dropdown button", element.msaa_role);
            return Err(unavailable(target, action, why));
        }
        let Some((_, top, right, bottom)) = element.rect else {
            return Err(unavailable(target, action, "its bounds are not known"));
        };
        // -4 puts the click safely inside the arrow region for the typical
        // ~12-16 px arrow width VCL uses.
        point = (right - 4, (top + bottom) / 2);
    }
    if element.read_while_minimized {
        target.onscreen(point)?;
    }
    Ok(point)
}

impl Aim {
    fn is_msaa(&self) -> bool {
        let element = self.target.element();
        element.is_some_and(|element| element.kind == SnapshotKind::Msaa)
    }

    fn recheck(&self) -> Result<(), Refusal> {
        match self.pixel {
            Some(pixel) => pixel.recheck(&self.target),
            None => self.target.refuse_blocked(),
        }
    }

    /// The recorder already photographed the point the call named. When the
    /// element moved, show where the input lands instead.
    fn move_to(&mut self, at: (i32, i32), action: &Click) {
        if at == self.at {
            return;
        }
        self.at = at;
        if let Some(recorded) = &action.recorded {
            recorded.capture(self.target.hwnd, i64::from(self.target.pid), || {
                crate::capture::screenshot_window_click_target(self.target.hwnd, at.0, at.1)
            });
        }
    }

    /// Resolve the point of an element that a coordinate has to hit.
    async fn come_onscreen(&mut self, scroll: bool, action: &Click) -> Result<(), Refusal> {
        let (target, at) = (self.target.clone(), self.at);
        let resolve = move || {
            let scrolled = if scroll {
                target.scroll_into_view()?
            } else {
                None
            };
            target.onscreen(scrolled.unwrap_or(at))
        };
        let at = blocking(resolve).await??;
        self.move_to(at, action);
        Ok(())
    }

    async fn read_live_center(&mut self, action: &Click) -> Result<(), Refusal> {
        let target = self.target.clone();
        let read = spawn_blocking(move || {
            let element = target.element().expect("a live button is an element");
            windows_enum::enabled_center_bounded(target.pid, target.hwnd, element)
        });
        let read = read.await.unwrap_or(Err(()));
        let center = read.as_ref().ok().and_then(|(_, center)| *center);
        self.target
            .refuse_enabled_read(read.map(|(enabled, _)| enabled), true)?;
        let live = center.ok_or_else(|| self.target.out_of_view(self.at))?;
        self.move_to(live, action);
        Ok(())
    }

    /// Run the pattern an explicit `action` names. [`Attempt::Fallback`] when
    /// the action is an ordinary click.
    async fn run_explicit(
        &self,
        action: &Click,
        mode: impl Into<ActualDelivery>,
    ) -> Result<Attempt, Refusal> {
        let Some(pattern) = explicit(action) else {
            return Ok(Attempt::Fallback);
        };
        let target = self.target.clone();
        let element = target.element().expect("a pixel has no pattern").clone();
        let (name, transport, outcome) =
            blocking(move || pattern.run(element, target.hwnd)).await?;
        let running = match outcome {
            PatternAction::Done => None,
            PatternAction::HandlerRunning => Some(notes::STILL_RUNNING),
            // `win32_fallback_action` advertises select on native radio
            // buttons without the pattern; the click selects them.
            PatternAction::Unsupported if action.action == "select" && self.is_native_radio() => {
                // The UIA call can outlive the original owner state.
                self.target.refuse_blocked_window()?;
                return Ok(Attempt::Fallback);
            }
            PatternAction::Unsupported => {
                return Err(unavailable(&self.target, action, format!("no UIA {name}")));
            }
            PatternAction::Failed(error) => {
                return Err(Refusal::uncertain(format!("UIA {name} failed: {error}")));
            }
            PatternAction::NoResponse => return Err(self.no_answer(name)),
        };
        Ok(Attempt::Done(
            DeliveryOutcome::sent(transport, mode)
                .by(format!("UIA {name}"))
                .at(self.at.0.into(), self.at.1.into())
                .noted(running),
        ))
    }

    fn no_answer(&self, pattern: &str) -> Refusal {
        self.target.silent(&format!("answer the UIA {pattern}"))
    }

    fn is_native_radio(&self) -> bool {
        let element = self.target.element();
        element
            .and_then(|element| element.cached_native_window_handle())
            .is_some_and(|handle| {
                !crate::win32::windows::window_closed_or_hidden(handle)
                    && crate::uia::inspect_win32_control_role(handle as isize)
                        == Some("RadioButton")
            })
    }

    /// A background click on a UIA element through its patterns: they work for
    /// UWP / modern XAML / web content where PostMessage(WM_LBUTTONDOWN) hits
    /// the outer HWND but never reaches the inner XAML/composition element.
    async fn press_element(&mut self, action: &Click) -> Result<Attempt, Refusal> {
        // UIA and posted-message routes can report success without a
        // user-visible effect on an iconic target.
        self.target.refuse_minimized()?;
        if let Some(done) = self.winui3_gesture(action).await {
            return done.map(Attempt::Done);
        }
        if crate::input::is_chromium_target_window(self.target.hwnd) {
            return self.select_tab(action).await;
        }
        // On native Qt windows, synchronous UIA `Invoke()` on a button that
        // opens a modal dialog blocks inside Qt's nested event loop until the
        // dialog closes and freezes UIA queries (#11784). Route eligible plain
        // buttons directly to verified `PostMessage` delivery instead.
        let qt_native_click = self
            .target
            .element()
            .is_some_and(|element| element.qt_native_click);
        if should_use_qt_native_element_click(
            qt_native_click,
            true,
            &action.button,
            action.count,
            &action.action,
        ) {
            self.refuse_stale_center()?;
            let expected_window_rect = self
                .target
                .element()
                .and_then(|element| element.window_rect);
            let (hwnd, pid) = (self.target.hwnd, self.target.pid);
            let (cx, cy) = self.at;
            let button = action.button.clone();
            let count = action.count;
            blocking(move || -> Result<(), Refusal> {
                verify_qt_native_click_target(hwnd, pid, cx, cy, expected_window_rect)?;
                mouse::post_click_screen(hwnd, cx, cy, count, &button).map_err(Refusal::from)
            })
            .await??;
            let sent =
                background_click(ActionTransport::WindowsPostMessage, &[]).at(cx.into(), cy.into());
            return Ok(Attempt::Done(sent));
        }
        if !click_uses_patterns(&action.action, &action.button, action.count, plain(action)) {
            return Ok(Attempt::Fallback);
        }
        let dialog =
            action.button == "left" && delivery::read_class_name(self.target.hwnd) == "#32770";
        let (target, at) = (self.target.clone(), self.at);
        let (done, failed) = blocking(move || run_patterns(&target, at, dialog)).await?;
        self.failed = failed;
        done
    }

    /// Direct Chromium UIA Invoke can return S_OK without firing a DOM event
    /// while occluded, and raises a fully occluded renderer. It gets the honest
    /// coordinate actuator. But a posted click may not activate a background
    /// browser tab; Select does. Other host items stay on the posted click:
    /// Select may only highlight an address-bar suggestion.
    async fn select_tab(&mut self, action: &Click) -> Result<Attempt, Refusal> {
        let tab = self
            .target
            .element()
            .filter(|e| e.is_browser_tab())
            .cloned();
        let Some(tab) = tab.filter(|_| action.button == "left" && action.count == 1) else {
            return Ok(Attempt::Fallback);
        };
        self.refuse_stale_center()?;
        let hwnd = self.target.hwnd;
        let (name, transport, outcome) =
            blocking(move || ClickPattern::SelectionItem.run(tab, hwnd)).await?;
        let running = match outcome {
            PatternAction::Done => None,
            PatternAction::HandlerRunning => Some(notes::STILL_RUNNING),
            PatternAction::Failed(_) => {
                self.failed.push(transport);
                return Ok(Attempt::Fallback);
            }
            PatternAction::Unsupported | PatternAction::NoResponse => return Ok(Attempt::Fallback),
        };
        let done = background_click(transport, &[]).by(format!("UIA {name}"));
        let done = done.at(self.at.0.into(), self.at.1.into());
        Ok(Attempt::Done(done.noted(running)))
    }

    /// A background click at a pixel hits the deepest element with an
    /// InvokePattern in the window's UIA subtree first. That works occluded,
    /// without a focus steal, and is the only path that lands on UWP / WebView2
    /// / DirectComposition surfaces, which route input through
    /// `Windows.UI.Input`, not WM_LBUTTONDOWN. A completed miss leaves plain
    /// Win32 controls to the posted message.
    ///
    /// UIA has no by-coordinate `ShowContextMenu`, and `Invoke()` is
    /// single-fire, so other clicks skip it. So does Chromium, whose Invoke is
    /// a false positive.
    async fn press_at_pixel(&self, action: &Click) -> Result<Attempt, Refusal> {
        if let Some(done) = self.winui3_gesture(action).await {
            return done.map(Attempt::Done);
        }
        let hwnd = self.target.hwnd;
        if !matches!(action.button.as_str(), "left" | "middle")
            || action.count != 1
            || crate::input::is_chromium_target_window(hwnd)
        {
            return Ok(Attempt::Fallback);
        }
        let (x, y) = self.at;
        let invoke = move || windows_enum::try_invoke_in_window_at_point(hwnd as isize, x, y);
        let invoked = spawn_blocking(invoke).await;
        finish_pixel_uia_attempt(invoked.unwrap_or(PointInvokeOutcome::Unavailable), self.at)
    }

    /// Clicks that can't reach a WinUI3 window (`WinUIDesktopWin32WindowClass`)
    /// in the background, except one: a left double-click on an InvokePattern
    /// element is a double UIA Invoke (see [`multi_invoke`]).
    ///
    /// UIA has no right-click analogue, the content island ignores posted
    /// `WM_*BUTTON`, and the pointer injector click-activates the frame, so
    /// everything else is refused instead of being a silent no-op.
    ///
    /// `None` for a single left click, which UIA Invoke already drives, and for
    /// other windows.
    async fn winui3_gesture(&self, action: &Click) -> Option<Result<DeliveryOutcome, Refusal>> {
        let (hwnd, count) = (self.target.hwnd, action.count);
        let single = count <= 1 && !matches!(action.button.as_str(), "right" | "middle");
        if single || !delivery::is_winui3_target_window(hwnd) {
            return None;
        }
        let left = count >= 2 && action.button == "left";
        if let Some(element) = self.target.element().filter(|_| left).cloned() {
            let invoked = spawn_blocking(move || multi_invoke(&element, hwnd, count));
            if let Some(Ok(())) = invoked.await.ok().flatten() {
                let route = ActionTransport::WindowsTargetedInjection;
                let done = DeliveryOutcome::sent(route, ActualDelivery::Unknown);
                return Some(Ok(done.by("UIA Invoke")));
            }
        }
        Some(Err(delivery::dropped(hwnd, Event::Click)))
    }

    /// The click no accessibility call made.
    async fn send_behind(&mut self, action: Click) -> Result<ActionTransport, Refusal> {
        let hwnd = self.target.hwnd;
        let chromium = crate::input::is_chromium_target_window(hwnd);
        let single = action.button == "left" && action.count == 1;
        let msaa = self.is_msaa();
        // A posted single left click reaches a fully occluded Chromium renderer
        // without changing foreground, z-order, or the real cursor. Every other
        // click on a surface known to drop posted ones is injected, which lands
        // while the point is visible and is refused while it is covered.
        let inject = !msaa
            && if chromium {
                !single
            } else {
                !delivery::posted_input_reaches(hwnd, Event::Click)
            };
        let page = chromium && single && !msaa;
        if page {
            // Posted at the center as it is, so check it here.
            self.refuse_stale_center()?;
            if self.live {
                self.target.refuse_blocked()?;
                self.target.refuse_covered(self.at)?;
            }
        } else if let Some(element) = self.target.element().filter(|_| !msaa) {
            if inject || element.read_while_minimized {
                self.come_onscreen(false, &action).await?;
            }
            // A failed pattern or a scroll can outlive the original owner state.
            self.target.refuse_blocked_window()?;
        }
        let ((x, y), pid) = (self.at, self.target.pid);
        let sent = blocking(move || {
            let Click { button, count, .. } = &action;
            if msaa {
                // NOT `accDoDefaultAction`: LO's MSAA impl applies the change
                // asynchronously and returns S_OK either way.
                return mouse::click_raised(hwnd, (x, y), Press::from(&action));
            }
            if inject {
                return inject::inject_click(hwnd, (x, y), *count, button);
            }
            anyhow::ensure!(
                !page || crate::win32::window_owner_pid(hwnd) == Some(pid),
                "the window closed before the click"
            );
            mouse::post_click_screen(hwnd, x, y, *count, button)
        });
        let sent = sent.await?;
        if inject {
            sent.map_err(delivery::undelivered)?;
            return Ok(ActionTransport::WindowsTargetedInjection);
        }
        sent?;
        Ok(if msaa {
            ActionTransport::WindowsMsaaAction
        } else {
            ActionTransport::WindowsPostMessage
        })
    }

    fn refuse_stale_center(&self) -> Result<(), Refusal> {
        let element = self.target.element();
        if element.is_some_and(|element| element.read_while_minimized) {
            return Err(self.target.out_of_view(self.at));
        }
        Ok(())
    }
}

/// Click through the first UIA pattern that succeeds, in
/// `click_pattern_order` for the control type, and list the calls that failed
/// before it.
///
/// Each call is wrapped in the UWP foreground-steal bypass, and runs on its own
/// thread with a deadline: Invoke runs the app's handler before it returns, so
/// a button that opens a modal dialog would otherwise hold the click until the
/// dialog closed. Each worker holds its own retained reference, so the element
/// outlives a call still running when the click returns.
fn run_patterns(
    target: &Target,
    (x, y): (i32, i32),
    dialog: bool,
) -> (Result<Attempt, Refusal>, Vec<ActionTransport>) {
    let mut failed = Vec::new();
    let element = target.element().expect("a pixel has no pattern");
    let Some((control_type, button)) = click_control(element.clone(), dialog) else {
        return (Err(target.silent("report its control type")), failed);
    };
    if let Some(button) = button {
        if let Err(cause) = dialog::prepare_button(element, target.hwnd, target.pid, button) {
            return (Err(Refusal::background(cause.to_string())), failed);
        }
    }
    for pattern in click_pattern_order(control_type) {
        let (name, transport, outcome) = pattern.run(element.clone(), target.hwnd);
        let running = match outcome {
            PatternAction::Unsupported => continue,
            PatternAction::Failed(error) => {
                tracing::debug!(target: "click", "UIA {name}: {error}, trying the next pattern");
                failed.push(transport);
                continue;
            }
            PatternAction::NoResponse => {
                let refusal = target.silent(&format!("answer the UIA {name}"));
                return (Err(after_failed_calls(refusal, &failed)), failed);
            }
            PatternAction::Done => None,
            PatternAction::HandlerRunning => Some(notes::STILL_RUNNING),
        };
        let done = background_click(transport, &failed)
            .by(format!("UIA {name}"))
            .at(x.into(), y.into())
            .noted(running);
        return (Ok(Attempt::Done(done)), failed);
    }
    (Ok(Attempt::Fallback), failed)
}

/// What to say when `refusal` ends an element click after `failed` UIA calls,
/// any of which may still have clicked it.
fn after_failed_calls(refusal: Refusal, failed: &[ActionTransport]) -> Refusal {
    if failed.is_empty() {
        return refusal;
    }
    let detail = format!(
        "{failed:?} returned an error and may have clicked, and the fallback ended with {}",
        refusal.code()
    );
    Refusal::uncertain(detail).reason("earlier_call_failed")
}

/// A background element click, with the pattern calls that failed before it.
fn background_click(transport: ActionTransport, failed: &[ActionTransport]) -> DeliveryOutcome {
    let mut sent = DeliveryOutcome::sent(transport, ActualDelivery::Background);
    for (index, attempted) in failed.iter().copied().enumerate() {
        sent.record.attempts.push(ActionAttempt {
            transport: attempted,
            delivery: ActualDelivery::Background,
            detail: Some("UIA provider action returned an error".into()),
        });
        sent.record.fallbacks.push(ActionFallback {
            from: attempted,
            to: failed.get(index + 1).copied().unwrap_or(transport),
            reason: "Previous UIA provider action failed".into(),
        });
    }
    sent
}

/// Route a background single left click on an eligible Qt plain button directly
/// to verified native `PostMessage` delivery when no explicit UIA pattern
/// action was requested.
///
/// `cua_driver_core::wire::input` defaults omitted `action` to `"press"`, while
/// callers may also pass `""`. Explicit pattern actions (`"invoke"`, `"toggle"`,
/// `"expand"`, `"select"`, `"collapse"`, etc.) continue through UIA patterns.
fn should_use_qt_native_element_click(
    qt_native_click: bool,
    background: bool,
    button: &str,
    count: usize,
    action: &str,
) -> bool {
    qt_native_click
        && background
        && button == "left"
        && count == 1
        && matches!(action, "" | "press")
}

/// Verify that the live window rectangle still matches the walk-stable
/// rectangle recorded when the element snapshot was taken.
fn qt_native_geometry_matches(
    expected: Option<(i32, i32, i32, i32)>,
    live: Option<(i32, i32, i32, i32)>,
) -> bool {
    expected.is_some() && expected == live
}

fn qt_native_click_refusal(
    code: RefusalCode,
    reason: &'static str,
    pid: u32,
    hwnd: u64,
    message: impl Into<String>,
) -> Refusal {
    Refusal::new(code, message.into())
        .reason(reason)
        .target(pid, hwnd)
}

/// Live safety re-checks before posting a background click to a native Qt
/// button: confirm posted input reaches the surface, enforce UIPI, verify
/// window ownership and native Qt class, reject minimized/hidden/disabled
/// windows (including owners blocked by a modal dialog), verify geometry did
/// not drift since the snapshot, and confirm the target point stays inside the
/// window and virtual desktop.
fn verify_qt_native_click_target(
    hwnd: u64,
    pid: u32,
    sx: i32,
    sy: i32,
    expected_window_rect: Option<(i32, i32, i32, i32)>,
) -> Result<(), Refusal> {
    use windows::Win32::{
        Foundation::HWND,
        UI::{Input::KeyboardAndMouse::IsWindowEnabled, WindowsAndMessaging::IsWindowVisible},
    };

    if !delivery::posted_input_reaches(hwnd, Event::Click) {
        return Err(delivery::dropped(hwnd, Event::Click).target(pid, hwnd));
    }
    crate::input::refuse_uipi(hwnd)?;
    if crate::win32::window_owner_pid(hwnd) != Some(pid) || !delivery::is_qt_native_window(hwnd) {
        return Err(qt_native_click_refusal(
            RefusalCode::WindowPidMismatch,
            "target_changed",
            pid,
            hwnd,
            format!("target Qt window 0x{hwnd:x} no longer belongs to pid {pid} or changed class"),
        ));
    }
    if crate::input::window_is_iconic(hwnd) {
        return Err(qt_native_click_refusal(
            RefusalCode::WindowMinimized,
            "window_minimized",
            pid,
            hwnd,
            format!(
                "target Qt window 0x{hwnd:x} is minimized; restore and re-snapshot before retrying"
            ),
        ));
    }
    if !unsafe { IsWindowVisible(HWND(hwnd as *mut _)) }.as_bool() {
        return Err(qt_native_click_refusal(
            RefusalCode::ElementNotVisible,
            "target_not_visible",
            pid,
            hwnd,
            format!("target Qt window 0x{hwnd:x} is not visible"),
        ));
    }
    if !unsafe { IsWindowEnabled(HWND(hwnd as *mut _)) }.as_bool() {
        return Err(qt_native_click_refusal(
            RefusalCode::ElementDisabled,
            "window_disabled",
            pid,
            hwnd,
            format!(
                "target Qt window 0x{hwnd:x} is disabled (likely blocked by a modal dialog); \
                 inspect the active dialog before retrying"
            ),
        ));
    }
    if !qt_native_geometry_matches(
        expected_window_rect,
        crate::uia::snapshot::read_window_rect(hwnd),
    ) {
        return Err(qt_native_click_refusal(
            RefusalCode::StaleElementToken,
            "element_geometry_changed",
            pid,
            hwnd,
            "element_geometry_changed: refresh get_window_state before clicking this Qt button",
        ));
    }
    if !crate::input::point_in_window_bounds(hwnd, sx, sy)
        || !crate::input::point_on_virtual_desktop(sx, sy)
    {
        return Err(qt_native_click_refusal(
            RefusalCode::StaleElementToken,
            "element_geometry_changed",
            pid,
            hwnd,
            format!("click point ({sx},{sy}) is outside target Qt window 0x{hwnd:x} bounds"),
        ));
    }
    Ok(())
}

/// Only a completed miss permits another transport. A provider may finish an
/// activation after the deadline, so errors must not replay the click.
fn finish_pixel_uia_attempt(
    outcome: PointInvokeOutcome,
    (x, y): (i32, i32),
) -> Result<Attempt, Refusal> {
    let status = match outcome {
        PointInvokeOutcome::Miss => return Ok(Attempt::Fallback),
        PointInvokeOutcome::Invoked => {
            let done = background_click(ActionTransport::WindowsUiaInvoke, &[]);
            let done = done.by("UIA Invoke").at(x.into(), y.into());
            return Ok(Attempt::Done(done));
        }
        PointInvokeOutcome::Busy => "busy",
        PointInvokeOutcome::Timeout => "timeout",
        PointInvokeOutcome::Unavailable => "unavailable",
    };
    let detail = format!("UI Automation did not say whether it clicked ({status})");
    Err(Refusal::new(RefusalCode::AppUnresponsive, detail).effect(Effect::Uncertain))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_completed_miss_permits_another_transport() {
        let finish = |outcome| finish_pixel_uia_attempt(outcome, (1, 2));
        assert!(matches!(
            finish(PointInvokeOutcome::Miss),
            Ok(Attempt::Fallback)
        ));
        assert!(matches!(
            finish(PointInvokeOutcome::Invoked),
            Ok(Attempt::Done(_))
        ));
        for outcome in [
            PointInvokeOutcome::Busy,
            PointInvokeOutcome::Timeout,
            PointInvokeOutcome::Unavailable,
        ] {
            let Err(refusal) = finish(outcome) else {
                panic!("an unanswered call must not be replayed");
            };
            assert_eq!(refusal.code(), "app_unresponsive");
            assert_eq!(refusal.fault().unwrap().effect, Effect::Uncertain);
        }
    }

    /// The reply may not offer a retry or claim that nothing was sent: the
    /// failed call may have clicked.
    #[test]
    fn a_refusal_after_a_failed_pattern_call_has_an_unknown_effect() {
        let refusal = || Refusal::background("the surface drops it");
        let unchanged = after_failed_calls(refusal(), &[]);
        assert_eq!(unchanged.to_string(), refusal().to_string());
        let carried = after_failed_calls(refusal(), &[ActionTransport::WindowsUiaInvoke]);
        let fault = carried.fault().unwrap();
        assert_eq!(fault.effect, Effect::Uncertain);
        assert_eq!(fault.reason, Some("earlier_call_failed"));
        assert!(fault.escalation.is_none());
        assert!(fault.detail.contains("background_unavailable"));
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

    #[test]
    fn qt_native_element_click_routing_and_geometry_guards() {
        // Both explicit empty action and the wire default `"press"` qualify for
        // direct native Qt click delivery.
        assert!(should_use_qt_native_element_click(
            true, true, "left", 1, ""
        ));
        assert!(should_use_qt_native_element_click(
            true, true, "left", 1, "press"
        ));

        // Explicit UIA pattern actions, foreground clicks, non-left buttons,
        // multi-clicks, and ineligible elements must stay on existing paths.
        for (eligible, bg, btn, count, action) in [
            (false, true, "left", 1, ""),
            (false, true, "left", 1, "press"),
            (true, false, "left", 1, ""),
            (true, false, "left", 1, "press"),
            (true, true, "right", 1, ""),
            (true, true, "middle", 1, ""),
            (true, true, "left", 2, ""),
            (true, true, "left", 1, "invoke"),
            (true, true, "left", 1, "toggle"),
            (true, true, "left", 1, "expand"),
            (true, true, "left", 1, "select"),
            (true, true, "left", 1, "collapse"),
            (true, true, "left", 1, "focus"),
        ] {
            assert!(
                !should_use_qt_native_element_click(eligible, bg, btn, count, action),
                "should not route natively for ({eligible}, {bg}, {btn}, {count}, {action:?})"
            );
        }

        let rect = Some((10, 20, 410, 320));
        assert!(qt_native_geometry_matches(rect, rect));
        assert!(!qt_native_geometry_matches(None, rect));
        assert!(!qt_native_geometry_matches(rect, None));
        assert!(!qt_native_geometry_matches(rect, Some((11, 20, 411, 320))));
        assert!(!qt_native_geometry_matches(rect, Some((10, 20, 420, 320))));

        let refusal = qt_native_click_refusal(
            RefusalCode::ElementDisabled,
            "window_disabled",
            42,
            0x1234,
            "blocked by modal",
        );
        assert_eq!(refusal.code(), "element_disabled");
        let fault = refusal.fault().expect("fault");
        assert_eq!(fault.effect, Effect::Refused);
        assert_eq!(fault.reason, Some("window_disabled"));
        assert_eq!(fault.target, (Some(42), Some(0x1234)));

        let result = cua_driver_core::protocol::ToolResult::from(refusal);
        assert_eq!(result.is_error, Some(true));
        let data = result.structured_content.as_ref().expect("structured");
        assert_eq!(data["status"], "refused");
        assert_eq!(data["code"], "element_disabled");
        assert_eq!(data["reason"], "window_disabled");
        assert_eq!(data["effect"], "refused");
        assert_eq!(data["pid"], 42);
        assert_eq!(data["window_id"], 0x1234);
    }
}

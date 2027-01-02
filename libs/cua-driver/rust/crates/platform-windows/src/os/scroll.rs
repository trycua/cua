// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `scroll`: a UIA scroll of the element, a wheel at the point, or scrollbar
//! messages to the window.

use super::{blocking, in_front, on_desktop, posted, target::Target, Native};
use crate::focus::{self, Front, Fronted, Purpose};
use crate::input::{
    delivery::{self, Event},
    mouse, NoActivateGuard,
};
use cua_driver_contract::{ScrollBy, ScrollDirection};
use cua_driver_core::os::Sent;
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery},
    desktop_state::spawn_blocking,
    os::{Aimed, Attempt, DeliveryOutcome, Input, Refusal, RefusalCode, Scroll},
};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GA_ROOT};

pub(crate) struct Aim {
    target: Target,
    /// The point on the screen, if the call names one.
    at: Option<(i32, i32)>,
    /// A background wheel for the panel under the point.
    wheel: Option<Wheel>,
}

struct Wheel {
    receiver: u64,
    at: (i32, i32),
    /// Where the window's bitmap began when the point was resolved.
    origin: (i32, i32),
    _still: NoActivateGuard,
}

/// The wheel detents of about one page.
const PAGE: i32 = 3;

/// Wheel detents as SendInput counts them, positive to the right or up, and
/// whether they are horizontal.
fn detents(action: &Scroll, page: i32) -> (i32, bool) {
    let step = if action.by == ScrollBy::Page { page } else { 1 };
    let (x, y) = action.delta(action.amount as i32 * step);
    if x != 0 {
        (x, true)
    } else {
        (-y, false)
    }
}

type Act = Aimed<Native, Scroll, Aim>;

impl Native {
    pub(super) async fn send_scroll(&self, input: Input<Self, Scroll>) -> Sent {
        if input.desktop {
            return self.scroll_screen(input).await;
        }
        let mut act = Aimed::prepare(self, input, Self::scroll_aim, Self::scroll_show).await?;
        if let Attempt::Done(sent) = self.control_scroll(&mut act).await? {
            return Ok(sent);
        }
        // Only a foreground wheel has a point here.
        if let Some(at) = act.aim.at {
            let hwnd = act.aim.target.hwnd;
            blocking(move || mouse::refuse_outside(hwnd, &[at])).await??;
        }
        act.deliver(self, Self::scroll_front, Self::bg_scroll, Self::fg_scroll)
            .await
    }

    async fn scroll_screen(&self, input: Input<Self, Scroll>) -> Result<DeliveryOutcome, Refusal> {
        let point = input
            .call
            .desktop_pixel(input.point.unwrap_or_default(), f64::trunc);
        // On the desktop a page is one detent too.
        let (ticks, horizontal) = detents(&input.action, 1);
        blocking(move || mouse::wheel(point, ticks, horizontal)).await??;
        Ok(on_desktop())
    }

    async fn scroll_aim(&self, input: &Input<Self, Scroll>) -> Result<Aim, Refusal> {
        let target = Target::of(input).await?;
        target.refuse_unready(false).await?;
        let (mut at, mut wheel) = (None, None);
        if input.point.is_some() {
            // An indexed action may already have reached the UIA provider.
            // Never substitute a posted wheel for it, even when a point was
            // also supplied.
            if input.call.delivery.is_foreground() {
                at = Some(self.window_point(input, target.hwnd)?);
            } else if target.element.is_none() {
                wheel = Some(self.wheel(input, &target).await?);
            }
        }
        Ok(Aim { target, at, wheel })
    }

    /// Only a wheel has a place the user could look at.
    async fn scroll_show(&self, act: &Act) {
        if let Some(Wheel { at, .. }) = act.aim.wheel {
            self.show_keys(&act.input.call, act.aim.target.hwnd, Some(at));
        }
    }

    fn scroll_front(&self, act: &Act) -> Option<Front> {
        act.aim.target.front(Purpose::Pointer)
    }
}

impl Native {
    /// WebView2/Tauri hosts can expose the indexed scroll container through
    /// UIA while their top-level HWND ignores WM_VSCROLL. The message path
    /// remains the fallback for native Win32 scrollbars. A Chromium top
    /// level is refused only after this route fails, never before it.
    async fn control_scroll(&self, act: &mut Act) -> Result<Attempt, Refusal> {
        let target = &act.aim.target;
        let Some(element) = target.element().filter(|element| element.is_uia()).cloned() else {
            return Ok(Attempt::Fallback);
        };
        let background = act.input.call.delivery.is_background();
        let still = if background {
            Some(target.hold_inactive().await?)
        } else {
            None
        };
        let (hwnd, action) = (target.hwnd, &act.input.action);
        let (direction, by, amount) = (action.direction, action.by, action.amount as u32);
        let scrolled = spawn_blocking(move || {
            let _still = still;
            // Its release gives the front back if the host took it all the same.
            let front = background.then(|| focus::behind(HWND(hwnd as *mut _)));
            let front = front.transpose()?;
            // Shield the host from self-activating while the scroll is handled
            // (same mechanism as the UIA Invoke path). Skipped when the target
            // already is the foreground window: nothing can be stolen then, and
            // disabling the window the user is in would swallow their input.
            let own = root(HWND(hwnd as *mut _));
            let shielded = front.as_ref().is_some_and(|(_, front)| root(*front) != own);
            let shield = if shielded { hwnd as isize } else { 0 };
            let settle = std::time::Duration::from_millis(if background { 50 } else { 0 });
            unsafe {
                crate::uia::scroll::scroll_element(
                    element.as_ptr(),
                    direction,
                    by,
                    amount,
                    shield,
                    settle,
                )
            }
        });
        if !matches!(scrolled.await, Ok(Ok(()))) {
            return Ok(Attempt::Fallback);
        }
        let done = DeliveryOutcome::sent(
            ActionTransport::WindowsUiaScroll,
            ActualDelivery::Background,
        );
        Ok(Attempt::Done(done.by("UIA Scroll")))
    }

    async fn bg_scroll(&self, act: Act) -> Result<DeliveryOutcome, Refusal> {
        let Aimed { input, aim } = act;
        let hwnd = aim.target.hwnd;
        if let Some(wheel) = aim.wheel {
            return turn_wheel(&input.action, aim.target, wheel).await;
        }
        // WM_VSCROLL/HSCROLL addresses the window's own scrollbar, not a point.
        // It is silently dropped by Chromium and may be by GTK.
        if input.point.is_some() || !delivery::posted_input_reaches(hwnd, Event::Scroll) {
            return Err(delivery::dropped(hwnd, Event::Scroll));
        }
        let Scroll {
            direction,
            by,
            amount,
        } = input.action;
        blocking(move || post_scrollbar(hwnd, direction, by, amount)).await??;
        Ok(DeliveryOutcome::sent(
            ActionTransport::WindowsTargetedInjection,
            ActualDelivery::Unknown,
        ))
    }

    /// A wheel at the point, or at the window's center. It is routed to the
    /// window under the pointer as queue-origin input, which Chromium and GTK
    /// accept.
    fn fg_scroll(&self, front: &Fronted, act: &Act) -> Result<DeliveryOutcome, Refusal> {
        let target = &act.aim.target;
        let center = || window_center(target.pid, target.hwnd);
        let at = act.aim.at.or_else(center).ok_or_else(|| {
            let detail = "the window has no bounds on the screen to turn the wheel in";
            target.refusal(RefusalCode::ForegroundUnavailable, detail)
        })?;
        let (ticks, horizontal) = detents(&act.input.action, PAGE);
        mouse::wheel_in(front, at, ticks, horizontal)?;
        let sent = in_front();
        Ok(sent.at(at.0.into(), at.1.into()))
    }
}

impl Native {
    /// WM_*SCROLL addresses the window's scrollbar. Chromium instead needs a
    /// wheel message for the specific panel under the point.
    async fn wheel(&self, input: &Input<Self, Scroll>, target: &Target) -> Result<Wheel, Refusal> {
        let hwnd = target.hwnd;
        let inside = |(x, y): (f64, f64)| x.is_finite() && y.is_finite() && x >= 0.0 && y >= 0.0;
        if input.window_id.is_none()
            || !input.point.is_some_and(inside)
            || !crate::input::is_chromium_target_window(hwnd)
        {
            return Err(delivery::dropped(hwnd, Event::Scroll));
        }
        let (px, py) = self.bitmap_point(input, hwnd)?;
        let origin = crate::capture::window_capture_origin(hwnd)
            .ok_or_else(|| Refusal::background("the window's position could not be read"))?;
        let at = (origin.0.checked_add(px)).zip(origin.1.checked_add(py));
        let at = at.ok_or_else(|| Refusal::background("the point is outside the screen"))?;
        target.refuse_if_window_unanswered().await?;
        let still = target.hold_inactive().await?;
        let receiver = mouse::pointer_receiver(hwnd, target.pid, at.0, at.1);
        Ok(Wheel {
            receiver: receiver.map_err(delivery::undelivered)?,
            at,
            origin,
            _still: still,
        })
    }
}

async fn turn_wheel(
    action: &Scroll,
    Target { pid, hwnd, .. }: Target,
    wheel: Wheel,
) -> Result<DeliveryOutcome, Refusal> {
    // A covered Chromium page ignores the posted wheel. Check after the
    // glide, which gives another window time to cover this one.
    if delivery::chromium_window_is_occluded(hwnd) {
        return Err(delivery::chromium_occluded(hwnd));
    }
    let (ticks, horizontal) = detents(action, PAGE);
    let at = wheel.at;
    let turned = spawn_blocking(move || {
        anyhow::ensure!(
            crate::capture::window_capture_origin(hwnd) == Some(wheel.origin),
            "the window moved"
        );
        mouse::post_wheel(hwnd, pid, wheel.receiver, at, ticks, horizontal)
    });
    turned
        .await
        .map_err(|error| Refusal::uncertain(format!("the wheel task failed: {error}")))?
        .map_err(delivery::undelivered)?;
    let sent = posted();
    Ok(sent.at(at.0.into(), at.1.into()))
}

fn root(hwnd: HWND) -> HWND {
    unsafe { GetAncestor(hwnd, GA_ROOT) }
}

fn window_center(pid: u32, hwnd: u64) -> Option<(i32, i32)> {
    use crate::win32::windows::{lookup_window_for_pid, PidWindowLookup};
    match lookup_window_for_pid(pid, hwnd) {
        PidWindowLookup::Found(w) => Some((w.x + w.width / 2, w.y + w.height / 2)),
        _ => None,
    }
}

fn post_scrollbar(
    hwnd: u64,
    direction: ScrollDirection,
    by: ScrollBy,
    amount: usize,
) -> anyhow::Result<()> {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        PostMessageW, SB_LINEDOWN, SB_LINELEFT, SB_LINERIGHT, SB_LINEUP, SB_PAGEDOWN, SB_PAGELEFT,
        SB_PAGERIGHT, SB_PAGEUP, WM_HSCROLL, WM_VSCROLL,
    };

    let (message, code) = match (direction, by) {
        (ScrollDirection::Up, ScrollBy::Line) => (WM_VSCROLL, SB_LINEUP),
        (ScrollDirection::Up, ScrollBy::Page) => (WM_VSCROLL, SB_PAGEUP),
        (ScrollDirection::Down, ScrollBy::Line) => (WM_VSCROLL, SB_LINEDOWN),
        (ScrollDirection::Down, ScrollBy::Page) => (WM_VSCROLL, SB_PAGEDOWN),
        (ScrollDirection::Left, ScrollBy::Line) => (WM_HSCROLL, SB_LINELEFT),
        (ScrollDirection::Left, ScrollBy::Page) => (WM_HSCROLL, SB_PAGELEFT),
        (ScrollDirection::Right, ScrollBy::Line) => (WM_HSCROLL, SB_LINERIGHT),
        (ScrollDirection::Right, ScrollBy::Page) => (WM_HSCROLL, SB_PAGERIGHT),
    };
    for _ in 0..amount {
        unsafe {
            PostMessageW(
                Some(HWND(hwnd as *mut _)),
                message,
                WPARAM(code.0 as usize),
                LPARAM(0),
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod element_refusal_tests {
    use super::super::{live_uia_root_snapshot, Native};
    use cua_driver_core::wire::Operation;

    #[tokio::test]
    #[ignore = "needs a live UIA root (interactive desktop); drives the per-process gate"]
    async fn an_element_scroll_refuses_while_its_app_holds_the_read_gate() {
        let pid = u32::MAX - 5;
        let native = Native::for_test();
        let snapshot = native
            .state
            .snapshots
            .publish(pid as i32, 0, live_uia_root_snapshot());
        let release = crate::uia::windows_enum::hold_process_gate(pid);
        let result = native
            .tool(Operation::Scroll)
            .invoke(serde_json::json!({
                "pid": pid,
                "element_token": cua_driver_core::element_token::token_for(snapshot, 0),
                "direction": "down",
            }))
            .await;
        release.send(()).unwrap();
        assert_eq!(
            result
                .structured_content
                .as_ref()
                .map(|value| value["code"].clone()),
            Some(serde_json::json!("app_unresponsive")),
            "{result:?}"
        );
    }
}

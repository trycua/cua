// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `scroll`: a UIA scroll of the element, a wheel at the point, or scrollbar
//! messages to the window.

use super::{
    backend::Native,
    target::{
        background_guard, input_window, position_keyboard_cursor, refuse_if_unanswered,
        refuse_if_window_unanswered,
    },
};
use crate::input::{delivery, inject, mouse, NoActivateGuard};
use crate::uia::snapshot::RetainedElement;
use async_trait::async_trait;
use cua_driver_contract::{ScrollBy, ScrollDirection};
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery},
    desktop_state::spawn_blocking,
    element_token::ResolvedElement,
    os_backend::{DeliveryOutcome, Event, Input, Perform, Refusal, Scroll},
};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GetForegroundWindow, GA_ROOT};

pub(crate) struct Aim {
    hwnd: u64,
    /// A background wheel for the panel under the point.
    wheel: Option<Wheel>,
}

struct Wheel {
    receiver: u64,
    at: (i32, i32),
    /// Where the window's bitmap began when the point was resolved.
    origin: (i32, i32),
    _guard: Option<NoActivateGuard>,
}

// An indexed action may already have reached the UIA provider. Never
// substitute a posted wheel for it, even when a point was also supplied.
fn explicit_wheel_point(indexed: bool, window: Option<u64>, hwnd: u64, (x, y): (f64, f64)) -> bool {
    !indexed && window == Some(hwnd) && x.is_finite() && y.is_finite() && x >= 0.0 && y >= 0.0
}

#[test]
fn background_wheel_never_replays_an_indexed_scroll_or_guesses_a_window() {
    assert!(explicit_wheel_point(false, Some(7), 7, (0.0, 1.5)));
    assert!(!explicit_wheel_point(true, Some(7), 7, (0.0, 1.5)));
    assert!(!explicit_wheel_point(false, None, 7, (0.0, 1.5)));
    assert!(!explicit_wheel_point(false, Some(8), 7, (0.0, 1.5)));
    for invalid in [-0.1, f64::NAN, f64::INFINITY] {
        assert!(!explicit_wheel_point(false, Some(7), 7, (invalid, 1.5)));
        assert!(!explicit_wheel_point(false, Some(7), 7, (0.0, invalid)));
    }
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

#[async_trait]
impl Perform<Scroll> for Native {
    type Aim = Aim;

    async fn on_screen(&self, input: Input<Self, Scroll>) -> Result<DeliveryOutcome, Refusal> {
        let (x, y) = input.point.unwrap_or_default();
        let (sx, sy) = (x as i32, y as i32);
        // On the desktop a page is one detent too.
        let (ticks, horizontal) = detents(&input.action, 1);
        spawn_blocking(move || mouse::send_wheel_synthesized(sx, sy, ticks, horizontal))
            .await
            .map_err(Refusal::task)??;
        Ok(DeliveryOutcome::untargeted(
            ActionTransport::WindowsSendInput,
        ))
    }

    async fn aim(&self, input: &Input<Self, Scroll>) -> Result<Aim, Refusal> {
        refuse_if_unanswered(input.pid, input.window_id, element(input), "scroll").await?;
        let hwnd = input_window(input.pid, input.window_id).await?;
        let wheel = match input.point {
            Some(point) if input.call.delivery.is_background() && input.index().is_none() => {
                Some(self.wheel(input, hwnd, point).await?)
            }
            _ => None,
        };
        Ok(Aim { hwnd, wheel })
    }

    /// Only a wheel has a place the user could look at.
    async fn show(&self, input: &Input<Self, Scroll>, aim: &Aim) {
        if let Some(Wheel { at: (x, y), .. }) = aim.wheel {
            let at = Some((x.into(), y.into()));
            position_keyboard_cursor(&self.state, &input.call, aim.hwnd, at).await;
        }
    }

    async fn behind(
        &self,
        input: Input<Self, Scroll>,
        Aim { hwnd, wheel }: Aim,
    ) -> Result<DeliveryOutcome, Refusal> {
        if let Some(wheel) = wheel {
            return turn_wheel(&input, hwnd, wheel).await;
        }
        if let Some(done) = scroll_element(&input, hwnd).await? {
            return Ok(done);
        }
        // WM_VSCROLL/HSCROLL addresses the window's own scrollbar, not a point.
        // It is silently dropped by Chromium and may be by GTK. The refusal
        // names a real recovery: the foreground wheel below reaches the
        // Chromium/GTK targets PostMessage can't.
        if input.point.is_some() || !delivery::posted_input_reaches(hwnd, Event::Scroll) {
            return Err(delivery::dropped(hwnd, Event::Scroll));
        }
        let Scroll {
            direction,
            by,
            amount,
        } = input.action;
        spawn_blocking(move || post_scrollbar(hwnd, direction, by, amount))
            .await
            .map_err(Refusal::task)??;
        Ok(DeliveryOutcome::sent(
            ActionTransport::WindowsTargetedInjection,
            ActualDelivery::Unknown,
        ))
    }

    /// SendInput MOUSEEVENTF_WHEEL at the point, or at the target window's
    /// screen center. The wheel routes to the window under the cursor —
    /// queue-origin input Chromium/GTK accept — so it lands where PostMessage
    /// WM_*SCROLL is dropped.
    async fn in_front(
        &self,
        input: Input<Self, Scroll>,
        Aim { hwnd, .. }: Aim,
    ) -> Result<DeliveryOutcome, Refusal> {
        if let Some(done) = scroll_element(&input, hwnd).await? {
            return Ok(done);
        }
        let pid = input.pid;
        let (x, y) = match input.point {
            Some(point) => self.window_point(&input.call, pid, hwnd, point)?,
            None => spawn_blocking(move || window_center(pid, hwnd))
                .await
                .ok()
                .flatten()
                .ok_or_else(|| {
                    Refusal::failed(format!(
                        "scroll: could not resolve on-screen bounds for window {hwnd:#x} \
                         (pid {pid}) to target the wheel. The window may be minimized or \
                         off-screen — call bring_to_front first."
                    ))
                })?,
        };
        let (ticks, horizontal) = detents(&input.action, PAGE);
        spawn_blocking(move || mouse::send_wheel_synthesized(x, y, ticks, horizontal))
            .await
            .map_err(Refusal::task)??;
        let sent = DeliveryOutcome::sent(ActionTransport::WindowsSendInput, input.call.delivery);
        Ok(sent.at(x.into(), y.into()))
    }
}

fn element(input: &Input<Native, Scroll>) -> Option<&RetainedElement> {
    match &input.element {
        ResolvedElement::Element { element, .. } => Some(element),
        ResolvedElement::None => None,
    }
}

impl Native {
    /// WM_*SCROLL addresses the window's scrollbar. Chromium instead needs a
    /// wheel message for the specific panel under the point.
    async fn wheel(
        &self,
        input: &Input<Self, Scroll>,
        hwnd: u64,
        point: (f64, f64),
    ) -> Result<Wheel, Refusal> {
        if !explicit_wheel_point(false, input.window_id, hwnd, point)
            || !crate::input::is_chromium_target_window(hwnd)
        {
            return Err(delivery::dropped(hwnd, Event::Scroll));
        }
        let (px, py) = self.bitmap_point(&input.call, input.pid, hwnd, point)?;
        let refuse = |cause| delivery::injection_failed(hwnd, Event::Scroll, &cause);
        let origin = crate::capture::window_capture_origin(hwnd)
            .ok_or_else(|| refuse(anyhow::anyhow!("Window origin unavailable. No wheel sent.")))?;
        let at = origin
            .0
            .checked_add(px)
            .zip(origin.1.checked_add(py))
            .ok_or_else(|| refuse(anyhow::anyhow!("Invalid wheel point. No input sent.")))?;
        refuse_if_window_unanswered(hwnd, "scroll").await?;
        let guard = background_guard(Some(hwnd), true).await?;
        let receiver = mouse::wheel_receiver(hwnd, input.pid, at.0, at.1).map_err(refuse)?;
        Ok(Wheel {
            receiver,
            at,
            origin,
            _guard: guard,
        })
    }
}

async fn turn_wheel(
    input: &Input<Native, Scroll>,
    hwnd: u64,
    wheel: Wheel,
) -> Result<DeliveryOutcome, Refusal> {
    // A covered Chromium page ignores the posted wheel. Check after the
    // glide, which gives another window time to cover this one.
    if delivery::chromium_window_is_occluded(hwnd) {
        return Err(delivery::chromium_occluded(hwnd));
    }
    let (ticks, horizontal) = detents(&input.action, PAGE);
    let Wheel {
        receiver,
        at,
        origin,
        ..
    } = wheel;
    let pid = input.pid;
    let posted = spawn_blocking(move || {
        anyhow::ensure!(
            crate::capture::window_capture_origin(hwnd) == Some(origin),
            "Window moved. No wheel sent."
        );
        mouse::post_wheel(hwnd, pid, receiver, at, ticks, horizontal)
    });
    posted
        .await
        .unwrap_or_else(|error| {
            Err(inject::StrokeInterrupted(format!(
                "the wheel outcome is unknown ({error}); check the scroll position first"
            ))
            .into())
        })
        .map_err(|error| delivery::injection_failed(hwnd, Event::Scroll, &error))?;
    let sent = DeliveryOutcome::sent(
        ActionTransport::WindowsPostMessage,
        ActualDelivery::Background,
    );
    Ok(sent.at(at.0.into(), at.1.into()))
}

/// WebView2/Tauri hosts can expose the indexed scroll container through
/// UIA while their top-level HWND ignores WM_VSCROLL. Prefer the
/// accessibility channel for an indexed target; the message path
/// remains the fallback for native Win32 scrollbars. A Chromium top
/// level is refused only after this route fails, never before it.
async fn scroll_element(
    input: &Input<Native, Scroll>,
    hwnd: u64,
) -> Result<Option<DeliveryOutcome>, Refusal> {
    let Some(element) = element(input).filter(|element| element.is_uia()).cloned() else {
        return Ok(None);
    };
    let background = input.call.delivery.is_background();
    let previous = background.then(|| unsafe { GetForegroundWindow() }.0 as isize);
    let _guard = background_guard(Some(hwnd), background).await?;
    // Shield the host from self-activating while the scroll is handled
    // (same mechanism as the UIA Invoke path). Skipped when the target
    // already is the foreground window: nothing can be stolen then, and
    // disabling the window the user is in would swallow their input.
    let shield = previous.map_or(0, |previous| {
        let target = root(hwnd as isize);
        if target.0.is_null() || target == root(previous) {
            0
        } else {
            hwnd as isize
        }
    });
    let settle = std::time::Duration::from_millis(if background { 50 } else { 0 });
    let (direction, amount) = (input.action.direction.as_str(), input.action.amount as u32);
    let scrolled = spawn_blocking(move || unsafe {
        crate::uia::scroll::scroll_element(element.as_ptr(), direction, amount, shield, settle)
    })
    .await;
    if !matches!(scrolled, Ok(Ok(()))) {
        return Ok(None);
    }
    if let Some(previous) = previous {
        // The shield and WS_EX_NOACTIVATE stayed armed through the
        // settle inside the UIA call; this only repairs a host that
        // still got activated (never expected, kept as a fail-safe).
        let front = HWND(previous as *mut _);
        let current = unsafe { GetForegroundWindow() };
        let target = root(hwnd as isize);
        if !front.0.is_null()
            && current != front
            && !target.0.is_null()
            && root(current.0 as isize) == target
        {
            unsafe {
                crate::input::force_foreground_attached(front);
                std::thread::sleep(std::time::Duration::from_millis(12));
                crate::input::force_foreground_attached(front);
            }
        }
    }
    Ok(Some(
        DeliveryOutcome::sent(
            ActionTransport::WindowsUiaScroll,
            ActualDelivery::Background,
        )
        .by("UIA Scroll"),
    ))
}

fn root(hwnd: isize) -> HWND {
    unsafe { GetAncestor(HWND(hwnd as *mut _), GA_ROOT) }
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
    use super::super::backend::{live_uia_root_snapshot, Native};
    use cua_driver_core::{os_backend::Operation, tool::Tool};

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

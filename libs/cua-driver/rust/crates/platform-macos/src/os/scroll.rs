// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Scroll what the call names: a text area through its own scroll bar, a
//! point through the wheel, and otherwise the focused view with keys.

use super::{
    cover,
    cursor::resolve_cursor_key,
    foreground::{Front, Guard},
    gate::admit_background,
    guarded::{run_guarded, run_input},
    key_scope::{acquire_key_scope, window_keyboard_action, KeyScopeHints},
    native::{event_transport, Native},
    px_frame,
    refuse::{bad_argument, needs_window},
    screen,
    text::is_chromium_identity,
};
use crate::{
    apps,
    ax::bindings::{
        copy_children, copy_element_attr, copy_string_attr, element_screen_rect, kAXErrorSuccess,
        main_thread_turn, perform_action, AXUIElementRef, Ax,
    },
    ax::snapshot::RetainedElement,
    events::{AxSignal, AxWait},
    input::{
        ax_actions,
        keyboard::{press_key, press_key_while},
        mouse::{scroll_wheel_at, scroll_wheel_desktop, Aim},
        skylight::{self, ForegroundTarget},
    },
    key_focus_guard::KEY_FOCUS,
    windows::{self, window_bounds_by_id, OnScreenWindows, PanelRoute},
};
use cua_driver_contract::{ScrollBy, ScrollDirection};
use cua_driver_core::os::Sent;
use cua_driver_core::{
    action_record::ActionTransport,
    background_input::BackgroundAction,
    desktop_capture_scale::require_desktop_state,
    desktop_state::{spawn_blocking, Dispatch},
    os::{Aimed, Attempt, DeliveryOutcome, Input, Refusal, RefusalCode, Scroll},
    pacing::poll_until,
};
use cursor_overlay::{OverlayCommand, OVERLAY};
use std::{thread::sleep, time::Duration};

/// How far one wheel notch goes: a few lines of text, or about a screenful.
const WHEEL_STEP_LINE_PX: i32 = 120;
const WHEEL_STEP_PAGE_PX: i32 = 600;
const SCROLL_PRE_FOCUS_SETTLE: Duration = Duration::from_millis(30);
const SCROLL_KEY_INTERVAL: Duration = Duration::from_millis(50);

/// Quartz wheel deltas, `(y, x)`: they point the other way from the content.
fn wheel_delta(scroll: &Scroll) -> (i32, i32) {
    let step = match scroll.by {
        ScrollBy::Page => WHEEL_STEP_PAGE_PX,
        _ => WHEEL_STEP_LINE_PX,
    };
    let (dx, dy) = scroll.delta(step);
    (-dy, -dx)
}

fn scroll_key(scroll: &Scroll) -> &'static str {
    match (scroll.by, scroll.direction) {
        (ScrollBy::Page, ScrollDirection::Down) => "pagedown",
        (ScrollBy::Page, ScrollDirection::Up) => "pageup",
        (_, direction) => direction.as_str(),
    }
}

fn drops_scrolls() -> Refusal {
    Refusal::background("a Chromium window drops wheel events and keys while it is behind")
        .reason("chromium_drops_background_scroll")
}

/// What takes the scroll.
enum Route {
    /// The scroll bar's own button: no activation, no window order change and
    /// no pointer.
    Button(Ax),
    Wheel(Aim),
    Keys,
}

pub(crate) struct ScrollAim {
    window: Option<u32>,
    element: Option<RetainedElement>,
    /// A background Chromium browser takes a wheel only while in front.
    browser: bool,
    windows: OnScreenWindows,
    route: Route,
}

impl ScrollAim {
    /// Prove for `action` that the exact window can take it in the background.
    async fn admit(
        &self,
        input: &Input<Native, Scroll>,
        action: BackgroundAction,
    ) -> Result<(), Refusal> {
        let window = self.window.filter(|_| !input.call.delivery.is_foreground());
        let Some(window) = window else {
            return Ok(());
        };
        let element = self.element.as_ref().map(RetainedElement::as_ptr);
        admit_background(input.pid as i32, window, element, action).await
    }

    /// The browser can leave the front while a gate, the drawn cursor or a
    /// settle takes its time, so this is asked again before each send.
    fn still_reaches(&mut self, pid: i32) -> Result<(), Refusal> {
        if self.browser && !wheel_reaches_window_in(pid, self.window, &mut self.windows) {
            return Err(drops_scrolls());
        }
        Ok(())
    }
}

type Act = Aimed<Native, Scroll, ScrollAim>;

impl Native {
    pub(super) async fn send_scroll(&self, input: Input<Self, Scroll>) -> Sent {
        if input.desktop {
            return self.scroll_screen(input).await;
        }
        let mut act = Aimed::prepare(self, input, Self::scroll_aim, Self::scroll_show).await?;
        if let Attempt::Done(sent) = self.control_scroll(&mut act).await? {
            return Ok(sent);
        }
        act.deliver(self, Self::scroll_front, Self::bg_scroll, Self::fg_scroll)
            .await
    }

    async fn scroll_screen(&self, input: Input<Self, Scroll>) -> Result<DeliveryOutcome, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let point = input
            .point
            .ok_or_else(|| bad_argument("a desktop scroll needs x and y"))?;
        // Pixels mean nothing before the session has seen the desktop.
        require_desktop_state("scroll", &input.call)?;
        let scale = screen::main_screen_size().map_or(1.0, |(_, _, scale)| scale);
        let (x, y) = screen::desktop_screenshot_point_for_scale(point.0, point.1, scale);
        cover::check("scroll", &input.call, vec![(x, y)]).await?;
        let (delta_y, delta_x) = wheel_delta(&input.action);
        let (prompt, amount) = (input.call.prompt, input.action.amount);
        run_input(move || scroll_wheel_desktop(prompt, x, y, delta_y, delta_x, amount)).await?;
        Ok(DeliveryOutcome::untargeted(ActionTransport::MacosCgEventHid).at(x, y))
    }

    async fn scroll_aim(&self, input: &Input<Self, Scroll>) -> Result<ScrollAim, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let pid = input.pid as i32;
        let background = !input.call.delivery.is_foreground();
        let (_, window, element) = self.target(input)?;
        let mut aim = ScrollAim {
            window,
            element,
            browser: background
                && is_chromium_identity(&apps::bundle_id_for_pid(pid).unwrap_or_default()),
            windows: OnScreenWindows::default(),
            route: Route::Keys,
        };
        // AppKit exposes the scroll bar's buttons beneath the text area's
        // AXScrollArea parent.
        let upright = matches!(
            input.action.direction,
            ScrollDirection::Up | ScrollDirection::Down
        );
        if let Some(element) = aim.element.clone().filter(|_| upright && window.is_some()) {
            aim.admit(input, BackgroundAction::AxSemantic).await?;
            let reverse = input.action.direction == ScrollDirection::Up;
            let page = input.action.by == ScrollBy::Page;
            let button = spawn_blocking(move || unsafe {
                scroll_bar_button(element.as_ptr() as AXUIElementRef, reverse, page)
            });
            if let Some(button) = button.await.map_err(Refusal::task)? {
                aim.route = Route::Button(button);
                return Ok(aim);
            }
        }
        aim.route = self.wheel_or_keys(input, &mut aim).await?;
        Ok(aim)
    }

    async fn scroll_show(&self, Aimed { input, aim }: &Act) {
        let Route::Wheel(at) = &aim.route else { return };
        let key = resolve_cursor_key(&input.call);
        if let Some(window) = aim.window {
            OVERLAY.send(&key, OverlayCommand::PinAbove(window.into()));
        }
        let (x, y) = at.screen;
        self.state.cursor_registry.aim(&key, x, y);
    }

    /// Keys take the focus of the window that has it, so they need no front.
    fn scroll_front(&self, Aimed { input, aim }: &Act) -> Option<Front> {
        let window = aim.window.filter(|_| !matches!(aim.route, Route::Keys))?;
        Some(Front::Window {
            target: ForegroundTarget::assist(input.pid as i32, window),
            undo_others: true,
            windows: OnScreenWindows::default(),
        })
    }
}

impl Native {
    async fn control_scroll(&self, act: &mut Act) -> Result<Attempt, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let Aimed { input, aim } = act;
        let (pid, amount) = (input.pid as i32, input.action.amount);
        let button = match &aim.route {
            Route::Button(button) if input.call.delivery.is_background() => button.clone(),
            _ => return Ok(Attempt::Fallback),
        };
        let pressed = spawn_blocking(move || unsafe { press_button(pid, &button, amount) });
        if pressed.await.map_err(Refusal::task)? {
            return Ok(Attempt::Done(DeliveryOutcome::sent(
                ActionTransport::MacosAxAction,
                input.call.delivery,
            )));
        }
        aim.route = self.wheel_or_keys(input, aim).await?;
        self.scroll_show(act).await;
        Ok(Attempt::Fallback)
    }

    async fn bg_scroll(&self, Aimed { input, mut aim }: Act) -> Result<DeliveryOutcome, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        // Whatever was read of the window order is from before the cursor moved.
        aim.windows.clear();
        match aim.route {
            Route::Wheel(at) => roll_wheel(&input, aim, at).await,
            _ => press_scroll_keys(&input, aim).await,
        }
    }

    fn fg_scroll(
        &self,
        front: &Guard,
        Aimed { input, aim }: &Act,
    ) -> Result<DeliveryOutcome, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let (pid, mode, amount) = (input.pid as i32, input.call.delivery, input.action.amount);
        let sent = front.send(|| {
            let at = match &aim.route {
                Route::Wheel(at) => Some(*at),
                Route::Button(button) if unsafe { press_button(pid, button, amount) } => {
                    // The app scrolls before it answers the press; let it
                    // finish that turn while it is still in front.
                    main_thread_turn(pid, Duration::from_millis(100));
                    return Ok(DeliveryOutcome::sent(ActionTransport::MacosAxAction, mode));
                }
                _ => aim.element.as_ref().and_then(|element| unsafe {
                    scrolled_into_view(element.as_ptr() as AXUIElementRef, aim.window)
                }),
            };
            let at = at.ok_or_else(|| {
                Refusal::new(
                    RefusalCode::ElementNotVisible,
                    "the element shows nowhere on screen",
                )
            })?;
            let (delta_y, delta_x) = wheel_delta(&input.action);
            scroll_wheel_at(pid, at, delta_y, delta_x, amount)?;
            let (x, y) = at.screen;
            Ok(DeliveryOutcome::sent(event_transport(mode), mode).at(x, y))
        });
        sent.map_err(Refusal::from)
    }
}

impl Native {
    /// The wheel goes to a screen point: only that scrolls a nested region that never takes the
    /// keys.
    async fn wheel_or_keys(
        &self,
        input: &Input<Self, Scroll>,
        aim: &mut ScrollAim,
    ) -> Result<Route, Refusal> {
        let pid = input.pid as i32;
        let foreground = input.call.delivery.is_foreground();
        // Chromium renderers drop background wheel events and keystrokes. The
        // exception is a Chrome-family browser whose target window is in front.
        let reached = if foreground {
            Ok(())
        } else if crate::browser::is_electron(pid) {
            Err(drops_scrolls())
        } else {
            aim.still_reaches(pid)
        };
        if let Err(refusal) = reached {
            aim.admit(input, BackgroundAction::AxSemantic).await?;
            return Err(refusal);
        }
        let at = if let Some(element) = aim.element.clone() {
            // AXScrollToVisible changes the app, so prove first that the cached
            // element still belongs to the requested window.
            aim.admit(input, BackgroundAction::AxSemantic).await?;
            let window = aim.window;
            let at = spawn_blocking(move || unsafe {
                scrolled_into_view(element.as_ptr() as AXUIElementRef, window)
            });
            at.await.ok().flatten()
        } else if let Some((x, y)) = input.point {
            let window = aim.window.ok_or_else(needs_window)?;
            let ratio = self.screenshot_scale(&input.call, pid, Some(window))?;
            let (frame, _) = px_frame::resolve_or_refuse(pid, window).await?;
            let (screen, local) = frame.to_screen(x * ratio, y * ratio);
            Some(Aim::in_window(window, screen, local))
        } else {
            None
        };
        let Some(at) = at else {
            return Ok(Route::Keys);
        };
        if !foreground {
            if let Some((window, local)) = at.window {
                if let Some(bounds) = window_bounds_by_id(window) {
                    px_frame::refuse_outside(window, local, &bounds)?;
                }
            }
            // The semantic gate above does not authorize pointer delivery.
            aim.admit(input, BackgroundAction::WindowPointer).await?;
        }
        Ok(Route::Wheel(at))
    }
}

async fn roll_wheel(
    input: &Input<Native, Scroll>,
    mut aim: ScrollAim,
    at: Aim,
) -> Result<DeliveryOutcome, Refusal> {
    let (pid, mode) = (input.pid as i32, input.call.delivery);
    aim.still_reaches(pid)?;
    let (delta_y, delta_x) = wheel_delta(&input.action);
    let amount = input.action.amount;
    let (rolled, changes) = run_guarded(
        Some(pid),
        KEY_FOCUS.prior(),
        "scroll.CGScrollWheel",
        &mut aim.windows,
        move || scroll_wheel_at(pid, at, delta_y, delta_x, amount),
    )
    .await;
    rolled?;
    let (x, y) = at.screen;
    Ok(changes.after(DeliveryOutcome::sent(event_transport(mode), mode).at(x, y)))
}

async fn press_scroll_keys(
    input: &Input<Native, Scroll>,
    mut aim: ScrollAim,
) -> Result<DeliveryOutcome, Refusal> {
    let (pid, mode) = (input.pid as i32, input.call.delivery);
    let (key, amount) = (scroll_key(&input.action), input.action.amount);
    let action = window_keyboard_action(BackgroundAction::GenericKey);
    aim.admit(input, action).await?;
    aim.still_reaches(pid)?;
    // The exact window takes the keys, as for press_key. If it can't be made
    // the key window, nothing is posted.
    let key_scope = acquire_key_scope(
        pid,
        aim.window,
        mode.is_foreground(),
        KeyScopeHints::default(),
    )
    .await?;
    if key_scope.is_some() {
        aim.windows.clear();
    }
    if let Err(refusal) = aim.still_reaches(pid) {
        // Hand the key window back off the runtime.
        let _ = spawn_blocking(move || drop(key_scope)).await;
        return Err(refusal);
    }
    let (element, window) = (aim.element.take(), aim.window);
    let exact = window.filter(|_| !mode.is_foreground());
    // Scroll keys in a search box can open autocomplete windows, and focusing
    // the element can activate the app, so both run guarded.
    let (sent, changes) = run_guarded(
        Some(pid),
        KEY_FOCUS.prior(),
        "scroll.CGEvent",
        &mut aim.windows,
        move || {
            // Hands the keyboard back when the worker ends.
            let scope = key_scope;
            if let Some(element) = element {
                let focused = || ax_actions::is_element_focused(pid, element.as_ptr());
                if !focused() {
                    let wait = AxWait::arm(pid, &[AxSignal::FocusedElement]);
                    let _ = ax_actions::focus_element(element.as_ptr());
                    wait.until_held(SCROLL_PRE_FOCUS_SETTLE, SCROLL_PRE_FOCUS_SETTLE, focused);
                }
                Dispatch::current().admit()?;
            }
            if let Some(window) = exact {
                send_background_scroll_keystrokes(pid, window, key, amount)?;
            } else {
                repeat_key(amount, "", || press_key(pid, key, &[]).map(|()| true))?;
            }
            // A borrowed key window must consume the last key before the scope
            // hands the keyboard back to its sibling.
            if amount != 0 && scope.as_ref().is_some_and(|scope| scope.posted_records()) {
                sleep(SCROLL_KEY_INTERVAL);
            }
            Ok(())
        },
    )
    .await;
    sent?;
    Ok(changes.after(DeliveryOutcome::sent(event_transport(mode), mode)))
}

/// Bring an element into view and aim at the part of it that shows.
unsafe fn scrolled_into_view(element: AXUIElementRef, window: Option<u32>) -> Option<Aim> {
    let read = || unsafe { element_screen_rect(element) };
    let before = read();
    let scrolled = perform_action(element, "AXScrollToVisible") == kAXErrorSuccess;
    let rect = scrolled
        .then(|| settled_move(before, read))
        .flatten()
        .or_else(read)?;
    let bounds = window.and_then(window_bounds_by_id);
    let frame = bounds.as_ref().map(|b| [b.x, b.y, b.width, b.height]);
    let point = element_wheel_point(rect, frame);
    Some(match window.zip(bounds.as_ref()) {
        Some((window, bounds)) => Aim::over(window, point, bounds),
        None => Aim::desktop(point.0, point.1),
    })
}

/// Send the key `amount` times, for as long as `send` finds its recipient.
fn repeat_key(
    amount: usize,
    lost: &str,
    mut send: impl FnMut() -> anyhow::Result<bool>,
) -> anyhow::Result<()> {
    for sent in 0..amount {
        if sent != 0 {
            sleep(SCROLL_KEY_INTERVAL);
        }
        let why = match send() {
            Ok(true) => continue,
            Err(error) if sent == 0 => return Err(error),
            Ok(false) => lost.to_owned(),
            Err(error) => error.to_string(),
        };
        let detail = format!("{why} after {sent} of {amount} scroll keys");
        let stopped = if sent == 0 {
            Refusal::failed(detail)
        } else {
            Refusal::uncertain(detail)
        };
        return Err(stopped.into());
    }
    Ok(())
}

/// Post `amount` scroll keys. An open panel's service is resolved once, so that the keys stop when
/// it closes instead of spilling into the host window.
fn send_background_scroll_keystrokes(
    pid: i32,
    wid: u32,
    key: &str,
    amount: usize,
) -> anyhow::Result<()> {
    if let Some(route) = PanelRoute::find(pid, Some(wid), true) {
        return repeat_key(amount, "the panel closed", || {
            press_key_while(route.recipient, key, &[], || route.holds(pid, Some(wid)))
        });
    }
    repeat_key(amount, "another window of the app took the focus", || {
        press_key_while(pid, key, &[], || {
            !skylight::sibling_window_focused(pid, wid)
        })
    })
}

/// The centre of the element's part inside the window, or of the whole element.
fn element_wheel_point(rect: [f64; 4], window: Option<[f64; 4]>) -> (f64, f64) {
    let [x, y, w, h] = window
        .and_then(|window| intersect(rect, window))
        .unwrap_or(rect);
    (x + w / 2.0, y + h / 2.0)
}

/// The part of rect `a` (`[x, y, w, h]`) inside `b`, if any.
fn intersect(a: [f64; 4], b: [f64; 4]) -> Option<[f64; 4]> {
    let (x, y) = (a[0].max(b[0]), a[1].max(b[1]));
    let w = (a[0] + a[2]).min(b[0] + b[2]) - x;
    let h = (a[1] + a[3]).min(b[1] + b[3]) - y;
    (w > 0.0 && h > 0.0).then_some([x, y, w, h])
}

/// Whether a wheel event reaches the window: Chromium drops it for all but its frontmost one.
fn wheel_reaches_window_in(
    pid: i32,
    window_id: Option<u32>,
    windows: &mut OnScreenWindows,
) -> bool {
    let frontmost = apps::frontmost_pid();
    match (window_id, frontmost) {
        (None, _) => frontmost == Some(pid),
        (Some(_), None) => false,
        (Some(window_id), Some(front)) => {
            let shown = windows.get_or_capture().iter().filter(|window| {
                window.is_on_screen
                    && window.layer == 0
                    && !crate::cursor::overlay::is_overlay_window(window.window_id)
            });
            let shown = shown.map(|window| (window.window_id, window.pid, &window.bounds));
            windows::is_front_window(shown, window_id, front)
        }
    }
}

/// How long a page may take to scroll an element into view.
const SCROLL_TO_VISIBLE_SETTLE: Duration = Duration::from_millis(40);
const SCROLL_TO_VISIBLE_POLL: Duration = Duration::from_millis(5);

/// Where an element that a scroll moved came to rest: the same on two reads. A scroll sends no
/// notice.
fn settled_move<T: PartialEq + Copy>(
    before: Option<T>,
    mut read: impl FnMut() -> Option<T>,
) -> Option<T> {
    let mut last = before;
    poll_until(SCROLL_TO_VISIBLE_SETTLE, SCROLL_TO_VISIBLE_POLL, || {
        came_to_rest(before, &mut last, read())
    })
}

/// One step of [`settled_move`]: `now`, when it is away from `before` and what
/// the read before it said.
fn came_to_rest<T: PartialEq + Copy>(
    before: Option<T>,
    last: &mut Option<T>,
    now: Option<T>,
) -> Option<T> {
    let previous = std::mem::replace(last, now);
    now.filter(|_| now != before && now == previous)
}

/// Longest a scroll bar button may take to move its scroll bar.
const SCROLL_STEP_SETTLE: Duration = Duration::from_millis(30);

/// The scroll bar button beside a native text area that scrolls it by a line
/// or a page.
unsafe fn scroll_bar_button(element: AXUIElementRef, reverse: bool, page: bool) -> Option<Ax> {
    if copy_string_attr(element, "AXRole").as_deref() != Some("AXTextArea") {
        return None;
    }
    let scroll_area = copy_element_attr(element, "AXParent")?;
    if copy_string_attr(*scroll_area, "AXRole").as_deref() != Some("AXScrollArea") {
        return None;
    }
    let mut buttons = Vec::new();
    collect_ax_buttons(*scroll_area, 0, &mut buttons);
    let base = if page && buttons.len() >= 4 { 2 } else { 0 };
    let index = base + usize::from(reverse);
    (index < buttons.len()).then(|| buttons.swap_remove(index))
}

/// Whether the button took at least one press.
unsafe fn press_button(pid: i32, button: &Ax, amount: usize) -> bool {
    let mut step: Option<AxWait> = None;
    for sent in 0..amount.max(1) {
        // The scroll bar's value moves with each press.
        if let Some(step) = step.replace(AxWait::arm(pid, &[AxSignal::ValueChanged])) {
            step.arrived(SCROLL_STEP_SETTLE);
        }
        if perform_action(**button, "AXPress") != kAXErrorSuccess {
            return sent != 0;
        }
    }
    true
}

/// The first four buttons under `element`.
unsafe fn collect_ax_buttons(element: AXUIElementRef, depth: usize, buttons: &mut Vec<Ax>) {
    if depth >= 4 {
        return;
    }
    for child in copy_children(element) {
        if buttons.len() >= 4 {
            return;
        }
        if copy_string_attr(*child, "AXRole").as_deref() == Some("AXButton") {
            buttons.push(child);
        } else {
            collect_ax_buttons(*child, depth + 1, buttons);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scrolled_element_is_read_where_it_rests_and_an_unmoved_one_is_not_a_move() {
        let run = |before, reads: &[Option<i32>]| {
            let mut last = before;
            reads
                .iter()
                .position(|now| came_to_rest(before, &mut last, *now).is_some())
        };
        let moves = [Some(0), Some(0), Some(5), Some(9), Some(9)];
        assert_eq!(run(Some(0), &moves), Some(4));
        assert_eq!(run(Some(0), &moves[..4]), None, "still moving");
        assert_eq!(run(Some(0), &[Some(0); 9]), None, "never moved");
        assert_eq!(run(Some(0), &[None; 9]), None, "unreadable");
        assert_eq!(run(Some(0), &[Some(9), None, Some(9)]), None);
        assert_eq!(run(None, &[Some(9), Some(9)]), Some(1));
    }

    #[test]
    fn scroll_keys_stop_once_their_recipient_is_gone() {
        let run = |amount, lost_after: usize| {
            let mut asked = 0;
            let sent = repeat_key(amount, "the panel closed", || {
                asked += 1;
                Ok(asked <= lost_after)
            });
            (asked, sent.map_err(|error| error.to_string()))
        };
        assert_eq!(run(2, 9), (2, Ok(())));
        let (asked, stopped) = run(5, 1);
        assert_eq!(asked, 2);
        assert!(stopped.unwrap_err().contains("after 1 of 5"));
    }

    /// A wheel event outside the window would miss it, so it goes to the part
    /// of the element that shows.
    #[test]
    fn the_wheel_goes_to_the_part_of_the_element_the_window_shows() {
        let window = Some([0.0, 0.0, 800.0, 600.0]);
        for (element, window, point) in [
            ([100.0, 100.0, 200.0, 100.0], window, (200.0, 150.0)),
            ([0.0, 50.0, 800.0, 3000.0], window, (400.0, 325.0)),
            (
                [100.0, -400.0, 200.0, 600.0],
                Some([0.0, 100.0, 800.0, 600.0]),
                (200.0, 150.0),
            ),
            ([0.0, 900.0, 200.0, 100.0], window, (100.0, 950.0)),
            ([0.0, 50.0, 800.0, 3000.0], None, (400.0, 1550.0)),
        ] {
            assert_eq!(element_wheel_point(element, window), point, "{element:?}");
        }
    }
}

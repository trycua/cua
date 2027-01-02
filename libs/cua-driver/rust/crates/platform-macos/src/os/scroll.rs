// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Scroll what the call names: a text area through its own scroll bar, a
//! point through the wheel, and otherwise the focused view with keys.

use super::{
    click::{click_defers_window_cache_invalidation, resolve_and_admit_window_pixel},
    cover,
    cursor::resolve_cursor_key,
    event_transport,
    foreground::{Front, Guard},
    gate::Asked,
    guarded::{run_guarded_with_snapshot, run_input},
    helper_surface::{self, Drawer, Hit},
    key_scope::{acquire_key_scope, window_keyboard_action, KeyScopeHints},
    px_frame,
    refuse::{bad_argument, needs_window},
    text::is_chromium_identity,
    timing::Steps,
    Native,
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
        skylight::{self, ForegroundTarget, WindowKeyScope},
    },
    window_change_detector::WindowChangeDetector,
    windows::{
        self, window_bounds_by_id, ActionWindowSnapshot, InvalidateWindowCacheGuard,
        OnScreenWindows, PanelRoute, WindowBounds,
    },
};
use cua_driver_contract::{ScrollBy, ScrollDirection};
use cua_driver_core::os::Sent;
use cua_driver_core::{
    action_record::ActionTransport,
    background_input::BackgroundAction,
    desktop_state::{spawn_blocking, Dispatch},
    element_token::ResolvedElement,
    os::{Aimed, Attempt, DeliveryOutcome, Input, Refusal, RefusalCode, Scroll},
    pacing::poll_until,
};
use cursor_overlay::{OverlayCommand, OVERLAY};
use std::{
    thread::sleep,
    time::{Duration, Instant},
};

/// How far one wheel notch goes: a few lines of text, or about a screenful.
const WHEEL_STEP_LINE_PX: i32 = 120;
const WHEEL_STEP_PAGE_PX: i32 = 600;
const SCROLL_PRE_FOCUS_SETTLE: Duration = Duration::from_millis(30);
const SCROLL_KEY_INTERVAL: Duration = Duration::from_millis(50);
/// WindowServer gives a real wheel event to the window under the pointer when it handles it, so the
/// window stays in front for a moment after the last one.
const REAL_WHEEL_SETTLE: Duration = Duration::from_millis(50);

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

pub(crate) fn scroll_defers_window_cache_invalidation(
    desktop: bool,
    has_element: bool,
    foreground: bool,
) -> bool {
    click_defers_window_cache_invalidation(desktop, has_element, foreground)
}

pub(crate) struct ScrollAim {
    window: Option<u32>,
    element: Option<RetainedElement>,
    /// A background Chromium browser takes a wheel only while in front.
    browser: bool,
    /// Another process that draws what is scrolled.
    drawer: Option<Drawer>,
    snapshot: ActionWindowSnapshot,
    route: Route,
    steps: Steps,
    _cache_guard: InvalidateWindowCacheGuard,
}

impl ScrollAim {
    /// Wheel events posted to the app don't reach what is scrolled, so only the real pointer does.
    fn needs_real_wheel(&self) -> bool {
        self.drawer
            .as_ref()
            .is_some_and(|drawer| !drawer.takes_mouse())
    }

    /// Refuse a wheel posted to the app when another process draws what is scrolled. One exact
    /// window in front takes the real wheel instead.
    fn refuse_posted_wheel(&self, pid: i32, foreground: bool) -> Result<(), Refusal> {
        match (&self.drawer, self.window) {
            (Some(drawer), Some(window)) if !foreground => drawer.refuse_mouse((pid, window)),
            (Some(drawer), None) if !drawer.takes_mouse() => Err(needs_window()),
            _ => Ok(()),
        }
    }

    /// Prove for `action` that the exact window can take it in the background,
    /// seeding `snapshot` and recording gate timings in `steps`.
    async fn admit(
        &mut self,
        input: &Input<Native, Scroll>,
        action: BackgroundAction,
    ) -> Result<(), Refusal> {
        let window = self.window.filter(|_| !input.call.delivery.is_foreground());
        let Some(window) = window else {
            return Ok(());
        };
        let element = self.element.as_ref().map(RetainedElement::as_ptr);
        let asked = Asked::new(input.pid as i32, window, action);
        asked
            .admit_from(&mut self.snapshot, element, None, &mut self.steps)
            .await
            .map(drop)
    }

    /// The browser can leave the front while a gate, the drawn cursor or a
    /// settle takes its time, so this is asked again off the runtime before
    /// each send.
    async fn still_reaches_async(&mut self, pid: i32) -> Result<(), Refusal> {
        if !self.browser {
            return Ok(());
        }
        let window = self.window;
        self.snapshot.invalidate_on_screen_if_epoch_changed();
        let mut windows = std::mem::take(self.snapshot.on_screen_mut());
        let (reaches, windows) = spawn_blocking(move || {
            let reaches = wheel_reaches_window_in(pid, window, &mut windows);
            (reaches, windows)
        })
        .await
        .map_err(Refusal::task)?;
        *self.snapshot.on_screen_mut() = windows;
        if !reaches {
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
        let _invalidate = InvalidateWindowCacheGuard::new();
        let mut steps = Steps::start("scroll", (input.pid, input.window_id), true);
        let (x, y) = input
            .point
            .ok_or_else(|| bad_argument("a desktop scroll needs x and y"))?;
        // Pixels mean nothing before the session has seen the desktop.
        cover::check("scroll", &input.call, vec![(x, y)]).await?;
        let (delta_y, delta_x) = wheel_delta(&input.action);
        let (prompt, amount) = (input.call.prompt, input.action.amount);
        let started = Instant::now();
        run_input(move || scroll_wheel_desktop(prompt, x, y, delta_y, delta_x, amount)).await?;
        steps.add("deliver_ms", started);
        Ok(DeliveryOutcome::untargeted(ActionTransport::MacosCgEventHid).at(x, y))
    }

    async fn scroll_aim(&self, input: &Input<Self, Scroll>) -> Result<ScrollAim, Refusal> {
        let pid = input.pid as i32;
        let foreground = input.call.delivery.is_foreground();
        let has_element = !matches!(input.element, ResolvedElement::None);
        let defer_invalidation =
            scroll_defers_window_cache_invalidation(input.desktop, has_element, foreground);
        let _cache_guard = if defer_invalidation {
            InvalidateWindowCacheGuard::on_drop()
        } else {
            InvalidateWindowCacheGuard::new()
        };
        let steps = Steps::start("scroll", (input.pid, input.window_id), foreground);
        let (_, window, element) = self.target(input)?;
        let mut snapshot = ActionWindowSnapshot::default();
        if defer_invalidation {
            if let Some(cached) = u32::try_from(pid)
                .ok()
                .and_then(crate::windows::cached_on_screen_for_observed_pid)
            {
                snapshot.seed_on_screen(cached);
            }
        }
        let mut aim = ScrollAim {
            window,
            element,
            browser: !foreground
                && is_chromium_identity(&apps::bundle_id_for_pid(pid).unwrap_or_default()),
            drawer: None,
            snapshot,
            route: Route::Keys,
            steps,
            _cache_guard,
        };
        let drawn = aim.element.as_ref().and_then(|element| {
            let element = element.ax()?;
            Some((Drawer::of(pid, element)?, element.clone()))
        });
        if let Some((drawer, element)) = drawn {
            let prompt = input.call.prompt;
            let admitted = spawn_blocking(move || drawer.admit(prompt, &element).map(|()| drawer));
            aim.drawer = Some(admitted.await.map_err(Refusal::task)??);
        }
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
                aim.steps.add("aim_ms", aim.steps.started());
                return Ok(aim);
            }
        }
        aim.route = self.wheel_or_keys(input, &mut aim).await?;
        aim.steps.add("aim_ms", aim.steps.started());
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
            target: ForegroundTarget {
                hid: aim.needs_real_wheel(),
                ..ForegroundTarget::assist(input.pid as i32, window)
            },
            undo_others: true,
            windows: aim.snapshot.on_screen().clone(),
        })
    }
}

impl Native {
    async fn control_scroll(&self, act: &mut Act) -> Result<Attempt, Refusal> {
        let Aimed { input, aim } = act;
        let (pid, amount) = (input.pid as i32, input.action.amount);
        let button = match &aim.route {
            Route::Button(button) if input.call.delivery.is_background() => button.clone(),
            _ => return Ok(Attempt::Fallback),
        };
        let _invalidate = InvalidateWindowCacheGuard::new();
        let pressed = spawn_blocking(move || unsafe { press_button(pid, &button, amount) });
        if pressed.await.map_err(Refusal::task)? {
            return Ok(Attempt::Done(DeliveryOutcome::sent(
                ActionTransport::MacosAxAction,
                input.call.delivery,
            )));
        }
        aim.snapshot.invalidate_after_mutation();
        aim.route = self.wheel_or_keys(input, aim).await?;
        self.scroll_show(act).await;
        Ok(Attempt::Fallback)
    }

    async fn bg_scroll(&self, Aimed { input, mut aim }: Act) -> Result<DeliveryOutcome, Refusal> {
        if aim.browser {
            // Re-check Chromium's frontmost window live after cursor placement.
            aim.snapshot.on_screen_mut().clear();
        } else {
            aim.snapshot.invalidate_on_screen_if_epoch_changed();
        }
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
        let _invalidate = InvalidateWindowCacheGuard::new();
        let (pid, mode, amount) = (input.pid as i32, input.call.delivery, input.action.amount);
        if aim.needs_real_wheel() {
            return real_wheel(front, input, aim);
        }
        let sent = front.send(|| {
            let at = match &aim.route {
                Route::Wheel(at) => Some(*at),
                Route::Button(button) if unsafe { press_button(pid, button, amount) } => {
                    // The app scrolls before it answers the press; let it
                    // finish that turn while it is still in front.
                    main_thread_turn(pid, Duration::from_millis(100));
                    return Ok(DeliveryOutcome::sent(ActionTransport::MacosAxAction, mode));
                }
                _ => element_in_view(aim),
            };
            let at = at.ok_or_else(shows_nowhere)?;
            // The wheel is addressed to the exact window, so no other app gets
            // it, but the window can have moved since the point was resolved.
            if let Some((window, _)) = at.window {
                cover::refuse_outside_now((pid, window), at.screen)?;
            }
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
            aim.still_reaches_async(pid).await
        };
        if let Err(refusal) = reached {
            aim.admit(input, BackgroundAction::AxSemantic).await?;
            return Err(refusal);
        }
        let aimed = if let Some(element) = aim.element.clone() {
            // AXScrollToVisible changes the app, so prove first that the cached
            // element still belongs to the requested window.
            aim.admit(input, BackgroundAction::AxSemantic).await?;
            aim.refuse_posted_wheel(pid, foreground)?;
            let window = aim.window;
            let at = spawn_blocking(move || unsafe {
                scrolled_into_view(element.as_ptr() as AXUIElementRef, window)
            });
            let resolved = at.await.ok().flatten();
            // `AXScrollToVisible` mutates the app and sleeps to settle.
            aim.snapshot.invalidate_after_mutation();
            resolved
        } else if let Some((x, y)) = input.point {
            let window = aim.window.ok_or_else(needs_window)?;
            let ratio = self.screenshot_scale(&input.call, pid, Some(window))?;
            // Shares `click`'s speculative observer path, single `HARD_DEADLINE`
            // `Asked::beside_with_window` lookup, bounds check against
            // `frame.bounds`, and `WindowPointer` admission.
            let at = resolve_and_admit_window_pixel(
                pid,
                window,
                foreground,
                |frame| Ok(frame.to_screen(x * ratio, y * ratio)),
                &mut aim.snapshot,
                &mut aim.steps,
            )
            .await?;
            aim.find_drawer(input, at).await?;
            return Ok(Route::Wheel(at));
        } else {
            None
        };
        let Some((at, bounds)) = aimed else {
            return focus_route(input, aim).await;
        };
        aim.find_drawer(input, at).await?;
        if !foreground {
            if let Some(((window, local), bounds)) = at.window.zip(bounds.as_ref()) {
                px_frame::refuse_outside(window, local, bounds)?;
            }
            // The semantic gate above does not authorize pointer delivery.
            aim.admit(input, BackgroundAction::WindowPointer).await?;
        } else if let Some(((window, _), bounds)) = at.window.zip(bounds.as_ref()) {
            cover::admit_points((pid, window), bounds, vec![at.screen]).await?;
        }
        Ok(Route::Wheel(at))
    }
}

impl ScrollAim {
    /// Read who draws the point that takes the wheel, and refuse a wheel that can't reach it.
    async fn find_drawer(&mut self, input: &Input<Native, Scroll>, at: Aim) -> Result<(), Refusal> {
        let pid = input.pid as i32;
        if let Some((window, _)) = at.window.filter(|_| !self.needs_real_wheel()) {
            let hit = Hit::at(input.call.prompt, (pid, window), at.screen).await?;
            self.drawer = hit.into_drawer();
        }
        self.refuse_posted_wheel(pid, input.call.delivery.is_foreground())
    }
}

/// Keys scroll the focused view. They don't reach one that a helper process draws, so there the
/// foreground turns the real wheel over it.
async fn focus_route(input: &Input<Native, Scroll>, aim: &mut ScrollAim) -> Result<Route, Refusal> {
    if aim.needs_real_wheel() {
        return Err(shows_nowhere());
    }
    let (pid, window, prompt) = (input.pid as i32, aim.window, input.call.prompt);
    let foreground = input.call.delivery.is_foreground();
    let found = spawn_blocking(move || -> Result<Option<(Aim, Drawer)>, Refusal> {
        let Some((element, drawer)) = helper_surface::focused(pid, window) else {
            return Ok(None);
        };
        drawer.admit(prompt, &element)?;
        if !foreground {
            drawer.refuse_keys((pid, window))?;
        }
        let window = window.ok_or_else(needs_window)?;
        let rect = unsafe { element_screen_rect(*element) }.ok_or_else(shows_nowhere)?;
        let (at, bounds) = aim_over(rect, Some(window));
        let bounds = bounds.ok_or_else(|| windows::gone(window))?;
        cover::refuse_outside_window((pid, window), &bounds, &[at.screen])?;
        Ok(Some((at, drawer)))
    });
    let Some((at, drawer)) = found.await.map_err(Refusal::task)?? else {
        return Ok(Route::Keys);
    };
    aim.drawer = Some(drawer);
    Ok(Route::Wheel(at))
}

/// Scroll what a helper process draws: with its scroll bar's button, or with the real wheel, which
/// WindowServer gives to whatever shows under the pointer.
fn real_wheel(
    front: &Guard,
    input: &Input<Native, Scroll>,
    aim: &ScrollAim,
) -> Result<DeliveryOutcome, Refusal> {
    let (pid, mode, amount) = (input.pid as i32, input.call.delivery, input.action.amount);
    let at = match &aim.route {
        Route::Wheel(at) => Some(*at),
        Route::Button(button) => {
            if front.send(|| Ok(unsafe { press_button(pid, button, amount) }))? {
                return Ok(DeliveryOutcome::sent(ActionTransport::MacosAxAction, mode));
            }
            front.send(|| Ok(element_in_view(aim)))?
        }
        Route::Keys => None,
    };
    let (x, y) = at.ok_or_else(shows_nowhere)?.screen;
    let (delta_y, delta_x) = wheel_delta(&input.action);
    let prompt = input.call.prompt;
    front.await_reachable(prompt, (x, y))?;
    front.send(|| {
        front.prove_reachable((x, y))?;
        scroll_wheel_desktop(prompt, x, y, delta_y, delta_x, amount)?;
        sleep(REAL_WHEEL_SETTLE);
        Ok(())
    })?;
    Ok(DeliveryOutcome::sent(ActionTransport::MacosCgEventHid, mode).at(x, y))
}

fn shows_nowhere() -> Refusal {
    Refusal::new(
        RefusalCode::ElementNotVisible,
        "the element shows nowhere on screen",
    )
}

/// The addressed element, brought into view.
fn element_in_view(aim: &ScrollAim) -> Option<Aim> {
    let element = aim.element.as_ref()?.as_ptr() as AXUIElementRef;
    unsafe { scrolled_into_view(element, aim.window) }.map(|(at, _)| at)
}

async fn roll_wheel(
    input: &Input<Native, Scroll>,
    mut aim: ScrollAim,
    at: Aim,
) -> Result<DeliveryOutcome, Refusal> {
    let (pid, mode) = (input.pid as i32, input.call.delivery);
    let (browser, window) = (aim.browser, aim.window);
    let snap_started = Instant::now();
    let mut snapshot = std::mem::take(&mut aim.snapshot);
    let watched = spawn_blocking(move || {
        snapshot.invalidate_on_screen_if_epoch_changed();
        if browser && !wheel_reaches_window_in(pid, window, snapshot.on_screen_mut()) {
            return Err(drops_scrolls());
        }
        let prior_front = snapshot.prior_front();
        let watch =
            WindowChangeDetector::snapshot_with_windows(prior_front, snapshot.on_screen_mut());
        Ok((snapshot, prior_front, watch))
    })
    .await
    .map_err(Refusal::task)?;
    aim.steps.add("watch_snap_ms", snap_started);
    let (snapshot, prior_front, watch) = watched?;
    let on_screen = snapshot.on_screen().clone();
    let (delta_y, delta_x) = wheel_delta(&input.action);
    let amount = input.action.amount;
    let (rolled, changes, guarded) = run_guarded_with_snapshot(
        Some(pid),
        prior_front,
        "scroll.CGScrollWheel",
        watch,
        on_screen,
        move || scroll_wheel_at(pid, at, delta_y, delta_x, amount),
    )
    .await;
    aim.steps.put("deliver_ms", guarded.deliver_ms);
    aim.steps.put("watch_detect_ms", guarded.watch_detect_ms);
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
    aim.still_reaches_async(pid).await?;
    aim.snapshot.invalidate_on_screen_if_epoch_changed();
    let on_screen_hint = aim.snapshot.on_screen();
    let hints = KeyScopeHints {
        focused_window: aim.snapshot.cached_focused_window_with_epoch(),
        focused_element_window: aim.window.and_then(|wid| {
            aim.snapshot
                .cached_focused_element_window_with_stamp(pid, wid)
        }),
        on_screen: on_screen_hint
            .as_deref()
            .is_some()
            .then(|| on_screen_hint.clone()),
    };
    // The exact window takes the keys, as for press_key. If it can't be made
    // the key window, nothing is posted.
    let scope_started = Instant::now();
    let key_scope = acquire_key_scope(pid, aim.window, mode.is_foreground(), hints).await?;
    aim.steps.add("key_scope_ms", scope_started);
    if key_scope
        .as_ref()
        .is_some_and(WindowKeyScope::mutated_focus)
    {
        crate::windows::invalidate_window_description_cache();
        aim.snapshot.clear_focus_after_scope_mutation();
        if let Some((focused, epoch)) = key_scope
            .as_ref()
            .and_then(WindowKeyScope::confirmed_focused_window)
        {
            aim.snapshot.seed_focused_window(Some(focused), epoch);
        }
    }
    let (browser, window) = (aim.browser, aim.window);
    if browser {
        // Re-check Chromium's frontmost window live after key-scope entry.
        aim.snapshot.on_screen_mut().clear();
    }
    let snap_started = Instant::now();
    let mut snapshot = std::mem::take(&mut aim.snapshot);
    // Move `key_scope` onto the blocking worker while the snapshot runs so
    // mid-snapshot cancellation or refusal drops it off the Tokio executor.
    let watched = spawn_blocking(move || {
        snapshot.invalidate_on_screen_if_epoch_changed();
        if browser && !wheel_reaches_window_in(pid, window, snapshot.on_screen_mut()) {
            let drop_started = Instant::now();
            drop(key_scope);
            return Err((
                drops_scrolls(),
                Some(drop_started.elapsed().as_millis() as u64),
            ));
        }
        let prior_front = snapshot.prior_front();
        let watch =
            WindowChangeDetector::snapshot_with_windows(prior_front, snapshot.on_screen_mut());
        Ok((snapshot, prior_front, watch, key_scope))
    })
    .await;
    aim.steps.add("watch_snap_ms", snap_started);
    let (snapshot, prior_front, watch, key_scope) = match watched {
        Ok(Ok(tuple)) => tuple,
        Ok(Err((refusal, drop_ms))) => {
            if let Some(ms) = drop_ms {
                aim.steps.put("key_scope_drop_ms", ms);
            }
            return Err(refusal);
        }
        Err(error) => return Err(Refusal::task(error)),
    };
    let on_screen = snapshot.on_screen().clone();
    let element = aim.element.take();
    let exact = window.filter(|_| !mode.is_foreground());
    // Scroll keys in a search box can open autocomplete windows, and focusing
    // the element can activate the app, so both run guarded.
    let (sent, changes, guarded) = run_guarded_with_snapshot(
        Some(pid),
        prior_front,
        "scroll.CGEvent",
        watch,
        on_screen,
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
    aim.steps.put("deliver_ms", guarded.deliver_ms);
    aim.steps.put("watch_detect_ms", guarded.watch_detect_ms);
    sent?;
    Ok(changes.after(DeliveryOutcome::sent(event_transport(mode), mode)))
}

/// Bring an element into view and aim at the part of it that shows, returning
/// the window bounds read alongside so callers validate without a second IPC.
unsafe fn scrolled_into_view(
    element: AXUIElementRef,
    window: Option<u32>,
) -> Option<(Aim, Option<WindowBounds>)> {
    let read = || unsafe { element_screen_rect(element) };
    let before = read();
    let scrolled = perform_action(element, "AXScrollToVisible") == kAXErrorSuccess;
    let rect = scrolled
        .then(|| settled_move(before, read))
        .flatten()
        .or_else(read)?;
    Some(aim_over(rect, window))
}

/// Aim at the part of `rect` that the window shows.
fn aim_over(rect: [f64; 4], window: Option<u32>) -> (Aim, Option<WindowBounds>) {
    let bounds = window.and_then(window_bounds_by_id);
    let frame = bounds.as_ref().map(|b| [b.x, b.y, b.width, b.height]);
    let point = element_wheel_point(rect, frame);
    let aim = match window.zip(bounds.as_ref()) {
        Some((window, bounds)) => Aim::over(window, point, bounds),
        None => Aim::desktop(point.0, point.1),
    };
    (aim, bounds)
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

    fn aim(executable: Option<&str>, window: Option<u32>) -> ScrollAim {
        ScrollAim {
            window,
            element: None,
            browser: false,
            drawer: executable.map(|path| Drawer::running(20, path)),
            snapshot: ActionWindowSnapshot::default(),
            route: Route::Keys,
            steps: Steps::start("scroll", (10, window.map(u64::from)), false),
            _cache_guard: InvalidateWindowCacheGuard::on_drop(),
        }
    }

    /// Neither a wheel posted to the app nor an unproven window reaches a helper's part.
    #[test]
    fn a_helpers_part_takes_only_the_real_wheel_of_one_window() {
        let pane = Some("/S/Desktop.appex/Contents/MacOS/Desktop");
        let behind = aim(pane, Some(7));
        assert!(behind.needs_real_wheel());
        let refused = behind.refuse_posted_wheel(10, false).unwrap_err();
        assert!(refused.is(RefusalCode::BackgroundUnavailable));
        let fault = refused.fault().unwrap();
        assert_eq!(fault.reason, Some("helper_process_surface"));
        assert!(behind.refuse_posted_wheel(10, true).is_ok());
        for foreground in [false, true] {
            assert!(aim(pane, None).refuse_posted_wheel(10, foreground).is_err());
        }
    }

    #[test]
    fn an_ordinary_app_keeps_the_posted_wheel() {
        for executable in [None, Some("/Applications/A.app/Contents/MacOS/A")] {
            for (window, foreground) in [(Some(7), false), (Some(7), true), (None, false)] {
                let aim = aim(executable, window);
                assert!(!aim.needs_real_wheel(), "{executable:?}");
                assert!(aim.refuse_posted_wheel(10, foreground).is_ok());
            }
        }
    }

    #[test]
    fn scroll_defers_window_cache_invalidation_only_for_background_window_scrolls() {
        for desktop in [false, true] {
            for has_element in [false, true] {
                for foreground in [false, true] {
                    assert_eq!(
                        scroll_defers_window_cache_invalidation(desktop, has_element, foreground),
                        !desktop && !has_element && !foreground,
                        "desktop={desktop} has_element={has_element} foreground={foreground}"
                    );
                }
            }
        }
    }
}

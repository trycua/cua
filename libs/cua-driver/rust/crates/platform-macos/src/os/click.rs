// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Click an element through accessibility, or a point: the element there when it takes a press,
//! otherwise mouse events routed to the process, or real ones in the foreground.

mod element;
mod hit_test;
pub(super) mod link;
mod press;
#[cfg(test)]
mod tests;

use super::{
    clicked_field::ClickedField,
    cover,
    cursor::resolve_cursor_key,
    event_transport,
    foreground::{Front, Guard},
    gate::{self, Asked, SpeculativeClickOutcome},
    guarded::{changes_since, run_input, BackgroundPixelFocus, KnownTarget},
    helper_surface::Hit,
    pixel_route::{self, PixelClickRoute},
    px_frame,
    refuse::{bad_argument, input_failed},
    timing::Steps,
    Native,
};
use crate::{
    apps,
    ax::bindings::AXUIElementRef,
    focus::key_focus::FocusGuard,
    input::{
        mouse::{button_named, click_desktop, click_pid, gesture_time, Aim, PidClick},
        skylight::ForegroundTarget,
    },
    key_focus_guard::{protect_with_front_windows, stacked, KEY_FOCUS},
    window_change_detector::{Snapshot, WindowChangeDetector},
    windows::{ActionWindowSnapshot, InvalidateWindowCacheGuard, OnScreenWindows},
};
use cua_driver_core::os::{Button, Sent, WindowTarget};
use cua_driver_core::{
    action_record::ActionTransport,
    background_input::BackgroundAction,
    command::Call,
    desktop_state::{desktop, spawn_blocking, Dispatch, UndoWatch},
    element_token::ResolvedElement,
    interactive_input::PointerButton,
    os::{Aimed, Attempt, Click, DeliveryOutcome, Effect, Hold, Input, Refusal},
    security_prompt::PromptInput,
};
use cursor_overlay::{OverlayCommand, OVERLAY};
use element::{
    ensure_enabled, ensure_observed_identity, ensure_sheet_target, resolve_element_click_action,
    validate_click_action, Admitted, AdmittedClick, ElementClick,
};
use hit_test::{press_under_point, refuse_menu_at, FailedPress};
use link::{resolve_live_link_point, PixelElementOrigin};
use std::{
    panic::{catch_unwind, resume_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Instant,
};

/// The app to go back to: a target that a failed AX press brought to the front is not it.
fn effective_prior_front(
    preserved_prior: Option<i32>,
    current_front: Option<i32>,
    target_pid: i32,
) -> Option<i32> {
    match preserved_prior {
        Some(prior) if prior != target_pid && current_front == Some(target_pid) => Some(prior),
        _ => current_front,
    }
}

/// The front app to assume before a raw pixel click. `None` reads it live, since an earlier press
/// can have changed it.
fn pixel_suppress_known_front(
    hit_test_attempted: bool,
    restore_to: Option<i32>,
    current_front: Option<i32>,
    known_front: Option<Option<i32>>,
) -> Option<Option<i32>> {
    if hit_test_attempted || restore_to != current_front {
        None
    } else {
        known_front
    }
}

/// A resolved window or screen point.
#[derive(Clone)]
pub(crate) struct PixelClick {
    pid: i32,
    /// Its window is the target, when the call names one.
    aim: Aim,
    /// The link the point is the centre of.
    origin: Option<PixelElementOrigin>,
}

/// What was read about a pixel click's window on the way: one lookup of its
/// owner and frame serves every check.
#[derive(Default)]
struct PixelFacts {
    snapshot: ActionWindowSnapshot,
    /// What was read at the point, or `None` when it must be read again.
    under_point: Option<Hit>,
    /// A press of the element there failed, with this app in front before it.
    failed_press: Option<Option<i32>>,
}

pub(super) fn click_defers_window_cache_invalidation(
    desktop: bool,
    has_element: bool,
    foreground: bool,
) -> bool {
    !desktop && !has_element && !foreground
}

/// What a click is aimed at.
pub(crate) struct ClickAim {
    steps: Steps,
    to: ClickTarget,
    _cache_guard: InvalidateWindowCacheGuard,
}

enum ClickTarget {
    Element(Arc<AdmittedClick>),
    Pixel(Box<PixelClick>, Box<PixelFacts>),
}

impl ClickTarget {
    /// Refuse mouse events to the app when another process draws the target.
    fn refuse_mouse(&self) -> Result<(), Refusal> {
        match self {
            Self::Element(click) => click.refuse_mouse(),
            Self::Pixel(click, facts) => match (click.window(), &facts.under_point) {
                (Some(window), Some(hit)) => hit.refuse_mouse((click.pid, window)),
                _ => Ok(()),
            },
        }
    }
}

impl ClickAim {
    fn window(&self) -> Option<u32> {
        match &self.to {
            ClickTarget::Element(click) => Some(click.click.wid),
            ClickTarget::Pixel(click, _) => click.window(),
        }
    }
}

type Act = Aimed<Native, Click, ClickAim>;

impl Native {
    pub(super) async fn send_click(&self, input: Input<Self, Click>) -> Sent {
        if input.desktop {
            return self.click_screen(input).await;
        }
        let session = input.call.session().map(str::to_owned);
        let pid = input.pid as i32;
        let mut act = Aimed::prepare(self, input, Self::click_aim, Self::click_show).await?;
        let window = act.aim.window();
        let (element, screen) = match &act.aim.to {
            ClickTarget::Element(click) => (Some(Arc::clone(click)), None),
            ClickTarget::Pixel(click, _) => (None, Some(click.aim.screen)),
        };
        let at_point = match screen.filter(|_| act.input.action.button == "left") {
            Some(screen) => {
                let read = move || ClickedField::before_click_at(pid, window, screen);
                spawn_blocking(read).await.ok().flatten()
            }
            None => None,
        };
        let sent = match self.control_press(&mut act).await? {
            Attempt::Done(sent) => sent,
            Attempt::Fallback => {
                act.deliver(self, Self::click_front, Self::bg_pointer, Self::fg_pointer)
                    .await?
            }
        };
        let field = match element {
            Some(click) => click.field(),
            None => at_point.map(Arc::new),
        };
        let clicked = &self.state.clicked;
        clicked.clicked(session.as_deref(), pid, window, field);
        Ok(sent)
    }

    async fn click_screen(&self, input: Input<Self, Click>) -> Result<DeliveryOutcome, Refusal> {
        let _cache_guard = InvalidateWindowCacheGuard::new();
        self.state.clicked.screen_used(input.call.session());
        self.desktop_click(input).await
    }

    pub(super) async fn button_target(&self, input: Input<Self, Click>) -> Result<Button, Refusal> {
        let pid = input.pid as i32;
        let aimed = self.click_aim(&input).await?;
        let (session, window) = (input.call.session(), aimed.window());
        self.state.clicked.clicked(session, pid, window, None);
        // A button that is down must come up wherever the pointer is.
        if input.action.hold != Some(Hold::Up) {
            aimed.to.refuse_mouse()?;
        }
        let (aim, windows) = match aimed.to {
            ClickTarget::Element(click) => {
                let target = spawn_blocking(move || {
                    click
                        .center()
                        .and_then(|center| click.click.pixel_target(center))
                })
                .await
                .map_err(Refusal::task)?;
                (
                    target.ok_or_else(|| {
                        Refusal::background("The control has no verified pointer target.")
                    })?,
                    OnScreenWindows::default(),
                )
            }
            ClickTarget::Pixel(click, mut facts) => {
                (click.aim, std::mem::take(facts.snapshot.on_screen_mut()))
            }
        };
        let (wid, local) = aim
            .window
            .ok_or_else(|| bad_argument("A pointer hold needs a window."))?;
        pixel_route::resolve(pid, Some(wid), pixel_route::PointerGesture::Other).await?;
        cover::refuse_point_under_own_popup(pid, wid, aim.screen.0, aim.screen.1, windows).await?;
        let mut button = Button::new(
            WindowTarget::new(input.pid, wid.into()),
            wid.into(),
            input.action.button,
            aim.screen,
            local,
        );
        button.gesture_time = gesture_time();
        Ok(button)
    }

    async fn click_aim(&self, input: &Input<Self, Click>) -> Result<ClickAim, Refusal> {
        let foreground = input.call.delivery.is_foreground();
        let has_element = !matches!(input.element, ResolvedElement::None);
        let _cache_guard =
            if click_defers_window_cache_invalidation(input.desktop, has_element, foreground) {
                InvalidateWindowCacheGuard::on_drop()
            } else {
                InvalidateWindowCacheGuard::new()
            };
        let mut steps = Steps::start("click", (input.pid, input.window_id), foreground);
        let to = match self.aim_click(input, &mut steps).await {
            Ok(to) => to,
            Err(refusal) => {
                steps.set_stop(gate::refusal_stop(&refusal));
                return Err(refusal);
            }
        };
        steps.add("aim_ms", steps.started());
        Ok(ClickAim {
            steps,
            to,
            _cache_guard,
        })
    }

    /// The overlay goes above the target window before the cursor glides in.
    async fn click_show(&self, Aimed { input, aim }: &Act) {
        let key = resolve_cursor_key(&input.call);
        let window = aim.window();
        let point = match &aim.to {
            ClickTarget::Element(click) => click.center(),
            ClickTarget::Pixel(click, _) => Some(click.aim.screen),
        };
        let Some((x, y)) = point.filter(|_| Dispatch::draw_cursor() && !key.is_empty()) else {
            return;
        };
        if let Some(wid) = window {
            OVERLAY.send(&key, OverlayCommand::PinAbove(wid.into()));
        }
        self.state.cursor_registry.aim(&key, x, y);
    }

    /// Without a window there is nothing to bring forward, so the click goes to
    /// the process all the same.
    fn click_front(&self, Aimed { input, aim }: &Act) -> Option<Front> {
        let window = aim.window()?;
        let (hid, owner_verified, windows) = match &aim.to {
            ClickTarget::Element(click) => {
                (click.needs_real_input(), false, OnScreenWindows::default())
            }
            // The HID tap has no pid addressing, so the window is proven.
            ClickTarget::Pixel(click, facts) => (
                true,
                owned_by(&facts.snapshot, click.pid, window),
                facts.snapshot.on_screen().clone(),
            ),
        };
        Some(Front::Window {
            target: ForegroundTarget {
                pid: input.pid as i32,
                window,
                hid,
                owner_verified,
            },
            undo_others: false,
            windows,
        })
    }
}

impl Native {
    /// A background press: of the element, or of what is under the point, so that no window has to
    /// become key for it. Web content takes the routed pixel path (`hit_test_acts_on`).
    async fn control_press(&self, act: &mut Act) -> Result<Attempt, Refusal> {
        let Aimed { input, aim } = act;
        if input.call.delivery.is_foreground() {
            return Ok(Attempt::Fallback);
        }
        let started = Instant::now();
        let pressed = match &mut aim.to {
            ClickTarget::Element(click) if click.by_pointer => {
                click.refuse_mouse()?;
                return Ok(Attempt::Fallback);
            }
            ClickTarget::Element(click) => {
                let click = Arc::clone(click);
                let pressed = spawn_blocking(move || click.press()).await;
                aim.steps.add("deliver_ms", started);
                pressed.map_err(Refusal::task).and_then(|pressed| pressed)
            }
            ClickTarget::Pixel(click, facts) => {
                let Some(window) = click.window() else {
                    return Ok(Attempt::Fallback);
                };
                let (pid, point) = (click.pid, click.aim.screen);
                let mut hit = match facts.under_point.take() {
                    Some(hit) => hit,
                    None => Hit::at(input.call.prompt, (pid, window), point).await?,
                };
                if !presses(&input.action, click) {
                    hit.refuse_mouse((pid, window))?;
                    return Ok(Attempt::Fallback);
                }
                let focus = input.action.action == "focus";
                let (snapshot, element) = (&mut facts.snapshot, hit.element.take());
                let pressed = press_under_point(snapshot, pid, window, focus, element).await;
                aim.steps.add("hit_test_ms", started);
                match pressed {
                    Ok(sent) => {
                        self.pulse(&input.call, point);
                        Ok(sent)
                    }
                    Err(failed) if focus => {
                        let why = failed.map_or_else(
                            || "nothing at the point takes the focus".into(),
                            |failed| failed.error,
                        );
                        Err(Refusal::background(why).reason("point_not_focused"))
                    }
                    Err(failed) => {
                        hit.refuse_mouse((pid, window))
                            .map_err(|refusal| after_press(refusal, failed.as_ref()))?;
                        facts.failed_press = failed.map(|failed| failed.prior_front);
                        return Ok(Attempt::Fallback);
                    }
                }
            }
        };
        pressed.map(Attempt::Done)
    }

    async fn bg_pointer(&self, act: Act) -> Result<DeliveryOutcome, Refusal> {
        let Aimed { input, mut aim } = act;
        match &mut aim.to {
            ClickTarget::Element(click) => {
                let (click, sending) = (Arc::clone(click), Instant::now());
                let center = click.center();
                let clicked = spawn_blocking(move || click.click_behind()).await;
                aim.steps.add("deliver_ms", sending);
                let clicked = clicked.map_err(Refusal::task).and_then(|clicked| clicked);
                if let (Ok(_), Some(center)) = (&clicked, center) {
                    self.pulse(&input.call, center);
                }
                clicked
            }
            ClickTarget::Pixel(click, facts) => {
                let (click, facts) = (PixelClick::clone(click), std::mem::take(&mut **facts));
                self.routed_click(input, click, facts, aim.steps).await
            }
        }
    }

    /// An activation can change whether a control is enabled, what it is and
    /// what it offers, so it is read again before the input.
    fn fg_pointer(
        &self,
        front: &Guard,
        Aimed { input, aim }: &Act,
    ) -> Result<DeliveryOutcome, Refusal> {
        let _invalidate = InvalidateWindowCacheGuard::new();
        match &aim.to {
            ClickTarget::Element(click) => click.click_in_front(front).inspect(|_| {
                if let Some(center) = click.center().filter(|_| click.by_pointer) {
                    self.pulse(&input.call, center);
                }
            }),
            ClickTarget::Pixel(click, _) => {
                self.pulse(&input.call, click.aim.screen);
                let clicked = click.click_in_front(front, input).map_err(Refusal::from);
                clicked.map(|point| self.pixel_clicked(input, click, point))
            }
        }
    }
}

/// A refusal of the mouse events that would follow a press. A press that failed may have acted.
fn after_press(refusal: Refusal, failed: Option<&FailedPress>) -> Refusal {
    let Some(FailedPress { error, .. }) = failed else {
        return refusal;
    };
    refusal.effect(Effect::Uncertain).beside(format!(
        "An accessibility press was tried first ({error}), so read the window before you click \
         again."
    ))
}

/// Whether a pixel click may press the element at its point. A link already is addressed, and a
/// SwiftUI hit-test can return the text or row around it.
fn presses(click: &Click, at: &PixelClick) -> bool {
    at.origin.is_none() && click.button == "left" && click.count == 1 && click.modifiers.is_empty()
}

impl Native {
    async fn aim_click(
        &self,
        input: &Input<Self, Click>,
        steps: &mut Steps,
    ) -> Result<ClickTarget, Refusal> {
        let pid = input.pid as i32;
        let (index, window_id, element) = self.target(input)?;
        let Click {
            button,
            count,
            modifiers,
            action,
            debug_image_out,
            ..
        } = &input.action;
        if element.is_none() {
            validate_click_action(action, None).map_err(|error| bad_argument(error.to_string()))?;
        }
        let mode = input.call.delivery;
        let foreground = mode.is_foreground();
        // PID-routed modifiers can look right for one AX poll and then collapse to a plain click.
        // Only the foreground holds real ones.
        if !modifiers.is_empty() && (!foreground || window_id.is_none()) {
            return Err(Refusal::background(
                "modifier keys can be held only for real input to an exact window",
            )
            .reason("modified_pointer_unavailable"));
        }
        if let (Some(idx), Some(wid), Some(element)) = (index, window_id, element) {
            let click = ElementClick {
                pid,
                wid,
                idx,
                element,
                mode,
                action: resolve_element_click_action(button, action.clone()),
                button: button.clone(),
                count: *count,
                modifiers: modifiers.clone(),
                cursor_key: resolve_cursor_key(&input.call),
                prompt: input.call.prompt,
            };
            let admitted = spawn_blocking(move || click.admit())
                .await
                .map_err(Refusal::task)?;
            return Ok(match admitted? {
                Admitted::Element(click) => ClickTarget::Element(click.into()),
                Admitted::Link(link) => {
                    let (aim, origin, snapshot, hit) = *link;
                    let origin = Some(origin);
                    let facts = PixelFacts {
                        snapshot,
                        under_point: Some(hit),
                        ..PixelFacts::default()
                    };
                    ClickTarget::Pixel(Box::new(PixelClick { pid, aim, origin }), Box::new(facts))
                }
            });
        }

        let point = input.point.expect("a click has an element or a point");
        let debug_image = debug_image_out.clone();
        let (aim, mut snapshot) = self
            .aim_at_pixel(&input.call, pid, window_id, point, debug_image, steps)
            .await?;
        if input.call.prompt == PromptInput::Decline {
            let (x, y) = aim.screen;
            spawn_blocking(move || crate::security_prompt::prove_press_at(pid, window_id, x, y))
                .await
                .map_err(Refusal::task)??;
        }
        let mut under_point = None;
        if let Some(wid) = window_id.filter(|_| !foreground) {
            if snapshot.on_screen().as_deref().is_none() {
                if let Some(cached) = u32::try_from(pid)
                    .ok()
                    .and_then(crate::windows::cached_on_screen_for_observed_pid)
                {
                    snapshot.seed_on_screen(cached);
                }
            }
            let menu_started = Instant::now();
            let context = button == "right";
            let (prompt, point) = (input.call.prompt, aim.screen);
            let checked = refuse_menu_at(prompt, &mut snapshot, pid, wid, point, context).await;
            steps.add("menu_check_ms", menu_started);
            under_point = checked?;
        }
        let click = PixelClick {
            pid,
            aim,
            origin: None,
        };
        let facts = PixelFacts {
            snapshot,
            under_point,
            failed_press: None,
        };
        Ok(ClickTarget::Pixel(Box::new(click), Box::new(facts)))
    }

    /// Show the click. It is drawn after any activation, so that it coincides
    /// with the click rather than with the focus change before it.
    fn pulse(&self, call: &Call, (x, y): (f64, f64)) {
        if Dispatch::draw_cursor() {
            let cursors = &self.state.cursor_registry;
            cursors.click(&resolve_cursor_key(call), x, y);
        }
    }

    /// Click a point of the desktop screenshot, whatever window is there.
    async fn desktop_click(&self, input: Input<Self, Click>) -> Result<DeliveryOutcome, Refusal> {
        let call = &input.call;
        let (x, y) = input.desktop_point(self).await?;
        let Click {
            button,
            count,
            modifiers,
            ..
        } = input.action;
        let windows = cover::check("click", call, vec![(x, y)]).await?;
        if Dispatch::draw_cursor() {
            let cursors = &self.state.cursor_registry;
            cursors.aim(&resolve_cursor_key(call), x, y);
        }
        let pointer = button_named(&button).unwrap_or(PointerButton::Left);
        let prompt = call.prompt;
        let clicked = run_input(move || {
            // Desktop scope posts at the HID tap, so that WindowServer delivers to the window
            // visible there.
            let modifiers: Vec<&str> = modifiers.iter().map(String::as_str).collect();
            crate::input::mouse::click_desktop_with_windows(
                prompt,
                (x, y),
                pointer,
                count,
                &modifiers,
                false,
                &|| Ok(()),
                windows.as_deref(),
            )
        })
        .await;
        apps::invalidate_frontmost_pid_cache();
        clicked?;
        self.pulse(call, (x, y));
        Ok(DeliveryOutcome::untargeted(ActionTransport::MacosCgEventHid).at(x, y))
    }

    /// Turn a point of the caller's screenshot into the point to click, and admit the click. One
    /// lookup of the window's owner and frame serves every check.
    async fn aim_at_pixel(
        &self,
        call: &Call,
        pid: i32,
        window_id: Option<u32>,
        (mut x, mut y): (f64, f64),
        debug_image_out: Option<String>,
        steps: &mut Steps,
    ) -> Result<(Aim, ActionWindowSnapshot), Refusal> {
        let capture_id = call.capture_id.as_deref();
        if capture_id.is_some() && debug_image_out.is_some() {
            return Err(bad_argument(
                "capture_id and debug_image_out can't be used together",
            ));
        }
        // Drawn before any coordinate translation, so the crosshair shows the
        // received point in the space the caller was reasoning in.
        if let Some(path) = debug_image_out {
            let wid = window_id.ok_or_else(|| bad_argument("debug_image_out needs window_id"))?;
            // The resize the calling session sees in get_window_state.
            let max_dim = self
                .state
                .session_config
                .effective_max_image_dimension(call.session(), &self.state.config.read().unwrap());
            run_input(move || {
                let frame = crate::capture::screenshot_window_image(wid)?;
                cua_driver_core::image_utils::write_crosshair_png(frame, max_dim, x, y, &path)
            })
            .await?;
        }
        if capture_id.is_none() {
            let ratio = self.screenshot_scale(call, pid, window_id)?;
            x *= ratio;
            y *= ratio;
        }

        let mut snapshot = ActionWindowSnapshot::default();
        let Some(wid) = window_id else {
            if capture_id.is_some() {
                return Err(bad_argument("capture_id needs window_id"));
            }
            return Ok((Aim::desktop(x, y), snapshot));
        };
        let project = |frame: &px_frame::WindowPxFrame| -> Result<_, Refusal> {
            let (x, y) = if capture_id.is_some() {
                let target = WindowTarget::new(pid as u32, wid.into());
                self.state
                    .captures
                    .admit_pixels(call, target.into(), frame.native_size, (x, y), &[], false)?
                    .point()
            } else {
                (x, y)
            };
            Ok(frame.to_screen(x, y))
        };
        let aim = resolve_and_admit_window_pixel(
            pid,
            wid,
            call.delivery.is_foreground(),
            project,
            &mut snapshot,
            steps,
        )
        .await?;
        Ok((aim, snapshot))
    }

    /// What a click that went out reports.
    fn pixel_clicked(
        &self,
        input: &Input<Self, Click>,
        click: &PixelClick,
        (x, y): (f64, f64),
    ) -> DeliveryOutcome {
        if (x, y) != click.aim.screen {
            let cursors = &self.state.cursor_registry;
            cursors.update_position(&resolve_cursor_key(&input.call), x, y);
        }
        let mode = input.call.delivery;
        let sent = DeliveryOutcome::sent(event_transport(mode), mode).at(x, y);
        match &click.origin {
            Some(origin) => sent.on(origin.role.clone(), origin.title.clone()),
            None => sent,
        }
    }

    /// Mouse events routed to the process.
    async fn routed_click(
        &self,
        input: Input<Self, Click>,
        click: PixelClick,
        mut facts: PixelFacts,
        mut steps: Steps,
    ) -> Result<DeliveryOutcome, Refusal> {
        let (pid, window_id) = (click.pid, click.window());
        let (x, y) = click.aim.screen;
        // The AX hit-test before this presses a popup's own element when AX puts
        // it in this window (Chrome's omnibox rows). A routed event cannot.
        let route_started = Instant::now();
        let gesture = if input.action.button == "left" && input.action.modifiers.is_empty() {
            pixel_route::PointerGesture::LeftClick
        } else {
            pixel_route::PointerGesture::Other
        };
        let behind = window_id.filter(|_| input.call.delivery.is_background());
        let uncovered = async {
            let Some(wid) = behind else { return Ok(()) };
            facts.snapshot.invalidate_on_screen_if_epoch_changed();
            let windows = std::mem::take(facts.snapshot.on_screen_mut());
            *facts.snapshot.on_screen_mut() =
                cover::refuse_point_under_own_popup(pid, wid, x, y, windows).await?;
            Ok::<_, Refusal>(())
        };
        // Background delivery cannot satisfy a toolkit that reads the
        // hardware pointer; refuse before any activation or dispatch.
        // Both only read, so neither waits for the other.
        let (uncovered, route) =
            tokio::join!(uncovered, pixel_route::resolve(pid, window_id, gesture));
        steps.add("route_ms", route_started);
        uncovered?;
        let route = route?;

        // One turn off the runtime: a request that ends meanwhile cannot drop
        // the click between the activation and the handback.
        let os = self.clone();
        let turn = spawn_blocking(move || {
            let sent = os.deliver_behind(&input, &click, facts, route, &mut steps);
            (sent, steps)
        });
        let (sent, mut steps) = turn.await.map_err(Refusal::task)?;
        let (sent, watch) = sent?;
        let watch_started = Instant::now();
        let changes = changes_since(watch).await;
        steps.add("watch_detect_ms", watch_started);
        Ok(changes.after(sent?))
    }

    /// Activate the window as far as the click needs, click, and hand the user's focus back.
    /// Blocks. Nothing was sent when there is no snapshot to compare with.
    fn deliver_behind(
        &self,
        input: &Input<Self, Click>,
        click: &PixelClick,
        facts: PixelFacts,
        route: PixelClickRoute,
        steps: &mut Steps,
    ) -> Result<(Result<DeliveryOutcome, Refusal>, Snapshot), Refusal> {
        let (button, count) = (&input.action.button, input.action.count);
        let (pid, window_id) = (click.pid, click.window());
        // A left click makes its window active inside its app, without raising it. Anything else
        // keeps the target from activating.
        let activates = button == "left" && route == PixelClickRoute::BackgroundPid;
        let activated = window_id.filter(|_| activates);

        // A pixel click can open a sheet or activate a tab, so it is watched as an AX press is.
        let prefocus_started = Instant::now();
        let undo = UndoWatch::arm();
        let (mut snapshot, failed_press) = (facts.snapshot, facts.failed_press);
        snapshot.invalidate_on_screen_if_epoch_changed();
        let current_front = snapshot.prior_front();
        let known_front = snapshot.cached_front_process_pid();
        let prior_front = effective_prior_front(failed_press.flatten(), current_front, pid);
        let on_screen = snapshot.on_screen_mut();
        let watch = if activated.is_some() {
            WindowChangeDetector::snapshot_allowing_activation_with_windows(
                prior_front,
                pid,
                on_screen,
            )
        } else {
            WindowChangeDetector::snapshot_with_windows(prior_front, on_screen)
        };
        // A raw click can open a menu (a popup drawn without AX, a canvas
        // context menu); keep the user's key focus if it does.
        let key_focus = (current_front != Some(pid))
            .then(|| protect_with_front_windows(pid, known_front, on_screen))
            .flatten();
        steps.add("prefocus_ms", prefocus_started);

        let mut focus = None;
        if let Some(wid) = activated {
            let enter_started = Instant::now();
            Dispatch::current().check()?;
            let known = KnownTarget {
                front: known_front,
                owner_verified: owned_by(&snapshot, pid, wid),
                focused_window: snapshot.cached_focused_window().map(|window| window.own),
                pinned_window: Dispatch::draw_cursor().then_some(wid),
            };
            let key = resolve_cursor_key(&input.call);
            let windows = snapshot.on_screen_mut();
            let entered =
                BackgroundPixelFocus::enter(undo, (pid, wid), prior_front, known, &key, windows);
            steps.add("focus_enter_ms", enter_started);
            focus = Some(entered?);
        }
        self.pulse(&input.call, click.aim.screen);

        snapshot.invalidate_on_screen_if_epoch_changed();
        let _invalidate = InvalidateWindowCacheGuard::new();
        let deliver_started = Instant::now();
        let guard = match activated {
            Some(_) => FocusGuard::default(),
            None => {
                let suppress_known_front = pixel_suppress_known_front(
                    failed_press.is_some(),
                    prior_front,
                    current_front,
                    known_front,
                );
                let stack = snapshot.on_screen().as_deref().map(stacked);
                KEY_FOCUS.guard_with_front(
                    pid,
                    prior_front,
                    suppress_known_front,
                    "click.pixel",
                    stack.as_ref(),
                )
            }
        };
        // The user's focus goes back even when the click panics.
        let clicked = catch_unwind(AssertUnwindSafe(|| {
            click.click_behind(route, pointer(button), count)
        }));
        guard.finish();
        steps.add("deliver_ms", deliver_started);

        let restore_started = Instant::now();
        let observed_front = focus.and_then(BackgroundPixelFocus::restore_blocking);
        if let Some(watch) = key_focus {
            watch.finish_with_observed_front(observed_front);
        }
        steps.add("focus_restore_ms", restore_started);

        let sent = clicked
            .unwrap_or_else(|panic| resume_unwind(panic))
            .map(|point| self.pixel_clicked(input, click, point))
            .map_err(|error| input_failed((pid, window_id), false, error));
        Ok((sent, watch))
    }
}

/// Resolve `wid`'s pixel frame and admit `WindowPointer` under a single
/// `gate::HARD_DEADLINE` anchor, using the observer-backed speculative path
/// when available and overlapping `px_frame` with `Asked::beside_with_window`
/// on fallback. Shared by pixel `click` and wheel `scroll`.
#[allow(clippy::type_complexity)]
pub(super) async fn resolve_and_admit_window_pixel(
    pid: i32,
    wid: u32,
    foreground: bool,
    project: impl Fn(&px_frame::WindowPxFrame) -> Result<((f64, f64), (f64, f64)), Refusal>,
    snapshot: &mut ActionWindowSnapshot,
    steps: &mut Steps,
) -> Result<Aim, Refusal> {
    let asked = Asked::new(pid, wid, BackgroundAction::WindowPointer);
    let bg_started = (!foreground).then(Instant::now);
    if let Some(started) = bg_started.filter(|_| pid > 0) {
        let snap_before = desktop().snapshot();
        let candidate = snap_before
            .connected
            .then(|| crate::events::active_geometry_observer_generation(pid as u32))
            .flatten()
            .and_then(|obs_gen| {
                let (desc, token) = crate::windows::observer_backed_cached_window_description(
                    wid, pid as u32, obs_gen,
                )?;
                (desc.window_id == wid
                    && px_frame::cached_dimensions_eligible(&desc, false)
                    && px_frame::framed(&desc, Some(pid)))
                .then_some((desc, obs_gen, token))
            });
        if let Some((desc, obs_gen, token)) = candidate {
            match asked
                .admit_speculative_pixel_click(desc, snap_before, obs_gen, token, started)
                .await
            {
                SpeculativeClickOutcome::Accepted(hit) => {
                    for (step, value) in [
                        ("aim_px_frame_ms", hit.px_ms),
                        ("aim_gate_ms", hit.gate_ms),
                        ("aim_gate_ax_ms", hit.ax_ms),
                        ("aim_gate_lock_ms", hit.lock_ms),
                        ("aim_gate_gathers", 1),
                    ] {
                        steps.put(step, value);
                    }
                    tracing::debug!(
                        window_id = wid,
                        px_frame_source = hit.source,
                        px_desc_source = "observer_cache",
                        "pixel frame"
                    );
                    snapshot.seed_window_description(hit.window);
                    snapshot.seed_focused_window(hit.focused_window, snap_before.epoch);
                    let (screen, local) = project(&hit.frame)?;
                    px_frame::refuse_outside(wid, local, &hit.frame.bounds)?;
                    return Ok(Aim::in_window(wid, screen, local));
                }
                SpeculativeClickOutcome::Fallback => {
                    crate::windows::invalidate_window_description(wid);
                }
                SpeculativeClickOutcome::TimedOut(timeout) => {
                    crate::windows::invalidate_window_description(wid);
                    for (step, value) in [
                        ("aim_px_frame_ms", timeout.px_ms),
                        ("aim_gate_ms", timeout.gate_ms),
                        ("aim_gate_ax_ms", timeout.ax_ms),
                        ("aim_gate_lock_ms", timeout.lock_ms),
                        ("aim_gate_gathers", timeout.gathers),
                    ] {
                        steps.put(step, value);
                    }
                    steps.set_stop(timeout.stop);
                    tracing::debug!(
                        window_id = wid,
                        px_desc_source = "observer_cache",
                        stop = timeout.stop,
                        "speculative pixel frame timed out"
                    );
                    return Err(timeout.refusal);
                }
            }
        }
    }
    // The gate reads the app while the window is looked up: the two take
    // about the same time, and neither needs the other. On background
    // delivery both share `gate::HARD_DEADLINE` (anchored to `bg_started`,
    // including any speculative Path-1 attempt) so a stalled WindowServer
    // lookup or discarded fallback cannot overshoot the deadline.
    let ((frame, description), early) = if let Some(started) = bg_started {
        let deadline = started + gate::HARD_DEADLINE;
        let lookup_ms = AtomicU64::new(u64::MAX);
        let lookup = async {
            let lookup_started = Instant::now();
            let resolved = px_frame::resolve_or_refuse_within(pid, wid, deadline).await;
            lookup_ms.store(
                lookup_started.elapsed().as_millis() as u64,
                Ordering::Release,
            );
            resolved
        };
        let result = asked
            .beside_with_window(started, lookup, |(_, desc)| Some(desc.clone()))
            .await;
        let recorded = lookup_ms.load(Ordering::Acquire);
        steps.put(
            "aim_px_frame_ms",
            if recorded == u64::MAX {
                started.elapsed().as_millis() as u64
            } else {
                recorded
            },
        );
        let (found, early) = match result {
            Ok(pair) => pair,
            Err(refusal) => {
                steps.set_stop(gate::refusal_stop(&refusal));
                return Err(refusal);
            }
        };
        (found, Some(early))
    } else {
        return admit_foreground_window_pixel_with(
            wid,
            px_frame::resolve_or_refuse(pid, wid),
            project,
            snapshot,
            steps,
        )
        .await;
    };
    snapshot.seed_window_description(description);
    let (screen, local) = project(&frame)?;
    if early.is_some() {
        px_frame::refuse_outside(wid, local, &frame.bounds)?;
        asked.admit_from(snapshot, None, early, steps).await?;
    }
    Ok(Aim::in_window(wid, screen, local))
}

#[allow(clippy::type_complexity)]
async fn admit_foreground_window_pixel_with(
    wid: u32,
    resolve_frame: impl std::future::Future<
        Output = Result<(px_frame::WindowPxFrame, crate::windows::WindowDescription), Refusal>,
    >,
    project: impl Fn(&px_frame::WindowPxFrame) -> Result<((f64, f64), (f64, f64)), Refusal>,
    snapshot: &mut ActionWindowSnapshot,
    steps: &mut Steps,
) -> Result<Aim, Refusal> {
    let started = Instant::now();
    let resolved = resolve_frame.await;
    steps.add("aim_px_frame_ms", started);
    let (frame, description) = match resolved {
        Ok(pair) => pair,
        Err(refusal) => {
            steps.set_stop(gate::refusal_stop(&refusal));
            return Err(refusal);
        }
    };
    let pid = description.pid;
    snapshot.seed_window_description(description);
    let (screen, local) = project(&frame)?;
    cover::admit_points((pid, wid), &frame.bounds, vec![screen]).await?;
    Ok(Aim::in_window(wid, screen, local))
}

/// Whether WindowServer already said that `window` is `pid`'s.
fn owned_by(snapshot: &ActionWindowSnapshot, pid: i32, window: u32) -> bool {
    let known = snapshot.cached_window_description(window);
    known.is_some_and(|known| known.pid == pid)
}

fn pointer(button: &str) -> PointerButton {
    button_named(button).unwrap_or(PointerButton::Left)
}

impl PixelClick {
    fn window(&self) -> Option<u32> {
        self.aim.window.map(|(wid, _)| wid)
    }

    /// The point to click now. A link can move until the click, so its point is
    /// resolved again right before it.
    fn prepare(&self, after_activation: bool) -> anyhow::Result<Aim> {
        let Some(PixelElementOrigin { element, label, .. }) = &self.origin else {
            return Ok(self.aim);
        };
        Dispatch::current().check()?;
        ensure_observed_identity(element)?;
        ensure_sheet_target(element)?;
        ensure_enabled(self.pid, element.as_ptr(), "AXPress", after_activation)?;
        let wid = self.window().unwrap_or_default();
        let raw = element.as_ptr() as AXUIElementRef;
        Ok(unsafe {
            let center = crate::ax::bindings::element_screen_center(raw);
            resolve_live_link_point(raw, label, wid, center)
        }?)
    }

    /// A real click. The pointer stays there, as on Windows and X11, for apps that read it when
    /// they handle the event. Returns the point.
    fn click_in_front(
        &self,
        front: &Guard,
        input: &Input<Native, Click>,
    ) -> anyhow::Result<(f64, f64)> {
        let point = self.prepare(true)?.screen;
        let Click {
            button,
            count,
            modifiers,
            ..
        } = &input.action;
        let modifiers: Vec<&str> = modifiers.iter().map(String::as_str).collect();
        let (prompt, button) = (input.call.prompt, pointer(button));
        front.await_reachable(prompt, point)?;
        let reachable = || front.prove_reachable(point);
        front
            .send(|| click_desktop(prompt, point, button, *count, &modifiers, false, &reachable))?;
        Ok(point)
    }

    /// Post the click to the process and return the screen point clicked.
    fn click_behind(
        &self,
        route: PixelClickRoute,
        button: PointerButton,
        count: usize,
    ) -> anyhow::Result<(f64, f64)> {
        let pid = self.pid;
        let aim = self.prepare(false)?;
        let delivery = match (route, aim.window) {
            (PixelClickRoute::BackgroundAppKitActivated, Some((wid, local))) => {
                use crate::input::appkit_activation::{click, hold_active};
                let height = crate::windows::window_bounds_by_id(wid)
                    .map(|bounds| bounds.height)
                    .ok_or_else(|| anyhow::anyhow!("window {wid} has no frame to click in"))?;
                let _lease = hold_active(pid, wid).map_err(|reason| anyhow::anyhow!(reason))?;
                click(pid, wid, aim.screen, local, height, count)?;
                return Ok(aim.screen);
            }
            (PixelClickRoute::BackgroundJavaAwt, _) => PidClick::JavaAwt,
            _ => PidClick::Background,
        };
        click_pid(pid, aim, button, count, delivery, &|| true)?;
        Ok(aim.screen)
    }
}

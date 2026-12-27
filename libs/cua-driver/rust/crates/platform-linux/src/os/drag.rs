// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A press at one point, held until another. A background drag needs a pointer
//! of the agent's own, or a toolkit that takes synthetic events.

use super::{
    backend::Native,
    budget::foreground_budget,
    cursor,
    element::{
        desktop_input_space, local_point, parse_mouse_button, screen_point, screenshot_scale,
        window_local_to_screen,
    },
    reach,
    refuse::{desktop_refusal, input_refusal, window_required, worked},
    sent::PointerRoute,
};
use crate::{
    input::{
        action::spawn_blocking_bounded,
        delivery::{BackgroundUnavailable, DeliveryMode},
        focus_guard::guarded,
        ForegroundOptions, VirtualPointerDrag,
    },
    interaction::{session_policy, with_target_foreground, with_x11_foreground},
    routes::DesktopDrag,
    toolkit::synthetic_pointer_is_dropped,
    wayland::{
        agent_seat::{
            self, Action,
            DeliveryRoute::{self, Background, Foreground},
        },
        is_inject_mode, is_wayland, seat_input, window_local_to_output, AimedPoint,
    },
};
use async_trait::async_trait;
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery},
    desktop_state::spawn_blocking,
    drag_path::DragPath,
    os_backend::{DeliveryOutcome, Drag, Input, InputFault, Perform, Refusal},
};
use cursor_overlay::{OverlayCommand, OVERLAY};
use std::time::Duration;

/// From and to.
type Ends<P = (f64, f64)> = [P; 2];

pub(crate) struct Aim {
    xid: u64,
    /// In the window's own pixels.
    local: Ends,
    route: Route,
}

enum Route {
    /// A compositor's agent seat, with the ends on the screen for the overlay.
    Seat(DeliveryRoute, Ends),
    Wayland(Ends<AimedPoint>),
    X11 {
        screen: Ends,
        /// GTK3 on Xvfb reads XI2 events of the agent's own XTEST pointer.
        gtk3: bool,
    },
}

/// The Wayland pointer routes (virtual pointer, libei, and the nested
/// cua-compositor socket) do not hold keyboard modifier state across a
/// gesture. Refused before any input rather than sent without the modifier.
fn no_modified_drag() -> Refusal {
    InputFault::ModifiedDrag {
        detail: "the pointer route cannot carry keyboard modifier state".into(),
    }
    .into()
}

fn rounded((x, y): (f64, f64)) -> (i32, i32) {
    (x.round() as i32, y.round() as i32)
}

fn both<T>(
    [from, to]: Ends,
    map: impl Fn((f64, f64)) -> anyhow::Result<T>,
) -> anyhow::Result<Ends<T>> {
    Ok([map(from)?, map(to)?])
}

/// How long the whole gesture may take.
fn budget(drag: &Drag) -> Duration {
    foreground_budget(drag.steps) + Duration::from_millis(drag.duration_ms)
}

#[async_trait]
impl Perform<Drag> for Native {
    type Aim = Aim;

    async fn on_screen(&self, input: Input<Self, Drag>) -> Result<DeliveryOutcome, Refusal> {
        let from = input.point.unwrap_or_default();
        let (drag, cursor_id) = (input.action, cursor::key(&input.call));
        let wayland = is_wayland();
        if !drag.modifiers.is_empty() {
            if wayland {
                return Err(no_modified_drag());
            }
            reach::admit_desktop_keys().await?;
        }
        let space = desktop_input_space().await?;
        // The overlay draws in layout coordinates, like the input below.
        let overlay = [from, drag.to].map(|point| {
            let (x, y) = rounded(point);
            let (x, y) = space.to_layout(x, y);
            (f64::from(x), f64::from(y))
        });
        let (duration_ms, steps) = (drag.duration_ms, drag.steps);
        let sent = spawn_blocking_bounded("desktop drag", budget(&drag), move |req| {
            let modifiers: Vec<&str> = drag.modifiers.iter().map(String::as_str).collect();
            let gesture = DesktopDrag {
                from: rounded(from),
                to: rounded(drag.to),
                steps,
                duration_ms,
                button: parse_mouse_button(&drag.button),
                modifiers: &modifiers,
            };
            crate::desktop::desktop().drag_desktop(req, &space, gesture)
        });
        let sent = self.beside_cursor(&cursor_id, overlay, (duration_ms, steps), sent);
        sent.await
            .map_err(Refusal::task)?
            .map_err(desktop_refusal)?;
        Ok(DeliveryOutcome::untargeted(if wayland {
            ActionTransport::LinuxWaylandVirtualPointer
        } else {
            ActionTransport::LinuxXTest
        }))
    }

    async fn aim(&self, input: &Input<Self, Drag>) -> Result<Aim, Refusal> {
        let (pid, drag, delivery) = (input.pid, &input.action, input.call.delivery);
        let xid = input.window_id.ok_or_else(|| window_required("drag"))?;
        let plain_left = drag.modifiers.is_empty() && drag.button == "left";
        if delivery.is_foreground() && !drag.modifiers.is_empty() {
            reach::admit_keys(pid, xid).await?;
        }
        let seat = seat_input::route(delivery);
        let gtk3 = !delivery.is_foreground()
            && plain_left
            && crate::input::gtk3_drag_available()
            && crate::input::targeted::synthetic_input_ignored_by(pid) == Some("GTK3");
        if seat != Some(Background) {
            if is_wayland() && !drag.modifiers.is_empty() {
                return Err(no_modified_drag());
            }
            reach::admit_chromium(pid, delivery)?;
            reach::admit_webkit_pointer(pid, delivery)?;
            if !gtk3 {
                reach::admit_synthetic_pointer(pid, delivery)?;
            }
            reach::admit_wayland_focus(delivery, true)?;
        }
        let local = if input.call.desktop_frame {
            let [from, to] = input.ends(1.0);
            [local_point(xid, from).await?, local_point(xid, to).await?]
        } else {
            input.ends(screenshot_scale(&self.state, &input.call, pid, Some(xid))?)
        };
        let on_output = |point| {
            let (x, y) = rounded(point);
            window_local_to_output(xid, x, y)
        };
        let route = if let Some(route) = seat {
            if !plain_left {
                let detail = match route {
                    Foreground => "foreground drag supports only an unmodified left button",
                    Background => "isolated drag supports only an unmodified left button",
                };
                return Err(seat_input::refusal(route, detail));
            }
            if route == Foreground {
                seat_input::foreground_available()?;
            }
            let ends = both(local, on_output).map_err(input_refusal)?;
            let ends = ends.map(|end| (f64::from(end.point.0), f64::from(end.point.1)));
            Route::Seat(route, ends)
        } else if is_wayland() {
            Route::Wayland(both(local, on_output).map_err(input_refusal)?)
        } else {
            let on_screen = move || both(local, |(x, y)| window_local_to_screen(xid, x, y));
            let screen = spawn_blocking(on_screen).await.map_err(Refusal::task)??;
            Route::X11 { screen, gtk3 }
        };
        Ok(Aim { xid, local, route })
    }

    async fn show(&self, input: &Input<Self, Drag>, aim: &Aim) {
        let (x, y) = match &aim.route {
            // The overlay follows a seat drag once it is under way.
            Route::Seat(..) => return,
            Route::Wayland([from, _]) => (f64::from(from.point.0), f64::from(from.point.1)),
            Route::X11 { screen, .. } => screen[0],
        };
        let (cursors, id) = (&self.state.cursor_registry, cursor::key(&input.call));
        OVERLAY.send(&id, OverlayCommand::PinAbove(aim.xid));
        cursors.show(&id);
        cursors.follow(&id, x, y);
        cursors.click(&id, x, y);
    }

    async fn behind(&self, input: Input<Self, Drag>, aim: Aim) -> Result<DeliveryOutcome, Refusal> {
        match aim.route {
            Route::Seat(route, screen) => {
                self.seat_drag(input, aim.xid, aim.local, route, screen)
                    .await
            }
            Route::Wayland(ends) => self.wayland_drag(input, aim.xid, aim.local, ends).await,
            Route::X11 { screen, gtk3 } => {
                if gtk3 || crate::input::real_pointer_input_available() {
                    self.own_pointer_drag(input, aim.xid, screen, gtk3).await
                } else {
                    self.posted_drag(input, aim.xid, aim.local).await
                }
            }
        }
    }

    async fn in_front(
        &self,
        input: Input<Self, Drag>,
        aim: Aim,
    ) -> Result<DeliveryOutcome, Refusal> {
        match aim.route {
            Route::Seat(route, screen) => {
                self.seat_drag(input, aim.xid, aim.local, route, screen)
                    .await
            }
            Route::Wayland(ends) => self.wayland_drag(input, aim.xid, aim.local, ends).await,
            Route::X11 { screen, .. } => self.x11_foreground_drag(input, aim.xid, screen).await,
        }
    }
}

impl Native {
    /// Move the drawn cursor along while `sent` is under way.
    async fn beside_cursor<T>(
        &self,
        cursor_id: &str,
        [from, to]: Ends,
        (duration_ms, steps): (u64, usize),
        sent: impl std::future::Future<Output = T>,
    ) -> T {
        let cursors = &self.state.cursor_registry;
        cursors.show(cursor_id);
        let drawn = cursors.drag(cursor_id, from, to, duration_ms, steps);
        tokio::join!(sent, drawn).0
    }

    async fn seat_drag(
        &self,
        input: Input<Self, Drag>,
        xid: u64,
        [from, to]: Ends,
        route: DeliveryRoute,
        screen: Ends,
    ) -> Result<DeliveryOutcome, Refusal> {
        let (pid, duration_ms, steps) = (input.pid, input.action.duration_ms, input.action.steps);
        let owner = input.call.named_cursor().map(str::to_owned);
        let drag = Action::Drag {
            from,
            to,
            duration_ms,
        };
        let (started, acknowledged) = tokio::sync::oneshot::channel();
        let (_cancellation, mut dispatch) = seat_input::spawn(&input.call, route, move |cancel| {
            agent_seat::execute(owner, (pid, xid), drag.into(), route, Some(started), cancel)
        })?;
        // Do not animate a drag that was refused. The compositor starts
        // the overlay clock only after accepting and pressing the button.
        let acknowledged = acknowledged.await.is_ok();
        let result = if acknowledged {
            let (cursors, id) = (&self.state.cursor_registry, cursor::key(&input.call));
            let [from, to] = screen;
            cursors.show(&id);
            cursors.follow(&id, from.0, from.1);
            tokio::select! {
                result = &mut dispatch => result,
                () = cursors.drag(&id, from, to, duration_ms, steps) => dispatch.await,
            }
        } else {
            dispatch.await
        };
        seat_input::finished(route, result, acknowledged)
    }

    /// Press, motion and release as one virtual-pointer (wlroots) or libei
    /// (GNOME/KDE) sequence, or through the nested compositor's socket.
    async fn wayland_drag(
        &self,
        input: Input<Self, Drag>,
        xid: u64,
        [from, to]: Ends,
        ends: Ends<AimedPoint>,
    ) -> Result<DeliveryOutcome, Refusal> {
        let (pid, drag, inject) = (input.pid, input.action, is_inject_mode());
        let button = parse_mouse_button(&drag.button);
        let (duration_ms, steps) = (drag.duration_ms, drag.steps);
        let sent = spawn_blocking_bounded("drag", budget(&drag), move |req| {
            if inject {
                return crate::wayland::inject_drag(req, pid, from, to, duration_ms, steps, button);
            }
            with_target_foreground(req, pid, xid, session_policy().gesture, |req| {
                let [from, to] = ends;
                crate::wayland::drag(req, xid, from, to, steps as u32, duration_ms, button)
            })
        });
        let shown = ends.map(|end| (f64::from(end.point.0), f64::from(end.point.1)));
        let id = cursor::key(&input.call);
        let timing = (duration_ms, steps);
        worked(self.beside_cursor(&id, shown, timing, sent).await)?;
        Ok(if inject {
            let transport = ActionTransport::LinuxCuaCompositorInject;
            DeliveryOutcome::sent(transport, ActualDelivery::Unknown)
        } else {
            let transport = ActionTransport::LinuxWaylandVirtualPointer;
            DeliveryOutcome::sent(transport, ActualDelivery::Foreground)
        })
    }

    async fn x11_foreground_drag(
        &self,
        input: Input<Self, Drag>,
        xid: u64,
        screen: Ends,
    ) -> Result<DeliveryOutcome, Refusal> {
        let drag = input.action;
        let (duration_ms, steps) = (drag.duration_ms, drag.steps);
        let sent = spawn_blocking_bounded("foreground drag", budget(&drag), move |req| {
            let modifiers: Vec<&str> = drag.modifiers.iter().map(String::as_str).collect();
            let ((from_x, from_y), (to_x, to_y)) = (rounded(screen[0]), rounded(screen[1]));
            let (opts, mode) = (ForegroundOptions::pointer(), session_policy().gesture);
            with_x11_foreground(req, xid, opts, mode, |req| {
                crate::input::send_drag_xtest_desktop_with_modifiers(
                    req,
                    from_x,
                    from_y,
                    to_x,
                    to_y,
                    parse_mouse_button(&drag.button),
                    duration_ms,
                    steps,
                    &modifiers,
                )
            })
        });
        let id = cursor::key(&input.call);
        let timing = (duration_ms, steps);
        worked(self.beside_cursor(&id, screen, timing, sent).await)?;
        let transport = ActionTransport::LinuxXTest;
        Ok(DeliveryOutcome::sent(transport, ActualDelivery::Foreground))
    }

    /// A separate master pointer of the agent's own. Xorg feeds it from a
    /// uinput slave, GTK3 on Xvfb from its own XTEST slave.
    async fn own_pointer_drag(
        &self,
        input: Input<Self, Drag>,
        xid: u64,
        screen: Ends,
        gtk3: bool,
    ) -> Result<DeliveryOutcome, Refusal> {
        let (pid, drag, id) = (input.pid, input.action, cursor::key(&input.call));
        let budget = budget(&drag);
        let gesture = VirtualPointerDrag {
            target_window: xid,
            button: parse_mouse_button(&drag.button),
            path: screen.map(rounded).to_vec(),
            duration_ms: drag.duration_ms,
            steps: drag.steps,
        };
        OVERLAY.send(&id, OverlayCommand::SetPressed(true));
        let session = id.clone();
        let sent = spawn_blocking_bounded("drag", budget, move |req| {
            let (sent, guard) = guarded(req, Some(pid), || {
                Ok(if gtk3 {
                    crate::input::send_gtk3_drag(req, pid, &session, &gesture)
                } else {
                    crate::input::send_virtual_pointer_drag(req, &session, &gesture)
                })
            })?;
            let mut effect = sent?;
            effect.focus_guard = guard;
            Ok(effect)
        })
        .await;
        OVERLAY.send(&id, OverlayCommand::SetPressed(false));
        let effect = worked(sent)?;
        let (x, y) = screen[1];
        self.state.cursor_registry.follow(&id, x, y);
        Ok(PointerRoute::Mpx(effect).outcome(input.call.delivery))
    }

    /// Legacy target-addressed XSendEvent gesture (headless servers / no
    /// uinput): only core-protocol toolkits accept it.
    async fn posted_drag(
        &self,
        input: Input<Self, Drag>,
        xid: u64,
        [from, to]: Ends,
    ) -> Result<DeliveryOutcome, Refusal> {
        use crate::input::{send_button_down, send_button_up, send_motion};
        if synthetic_pointer_is_dropped(input.pid) {
            return Err(BackgroundUnavailable::FocusedInputOnly.refusal());
        }
        let (cursors, id) = (&self.state.cursor_registry, cursor::key(&input.call));
        let button = parse_mouse_button(&input.action.button);
        let step_budget = foreground_budget(0);
        let ((from_x, from_y), (to_x, to_y)) = (rounded(from), rounded(to));
        OVERLAY.send(&id, OverlayCommand::SetPressed(true));
        let pressed = press_x11_drag_start(
            step_budget,
            move |req| send_button_down(req, xid, from_x, from_y, button),
            move |req| send_button_up(req, xid, from_x, from_y, button),
        );
        let mut result = worked(pressed.await);
        if result.is_ok() {
            let path = DragPath::new(from, to, input.action.steps);
            let pause = path.pause(Duration::from_millis(input.action.duration_ms));
            for point in path.points() {
                let (x, y) = rounded(point);
                let moved = spawn_blocking_bounded("drag", step_budget, move |req| {
                    send_motion(req, xid, x, y, Some(button))
                });
                result = worked(moved.await);
                if result.is_err() {
                    break;
                }
                if let Some((x, y)) = screen_point(xid, point).await {
                    cursors.follow(&id, x, y);
                }
                if !pause.is_zero() {
                    tokio::time::sleep(pause).await;
                }
            }
        }
        // XSendEvent does not read the call's action, so the release still
        // goes out if the call ends first.
        let released = spawn_blocking_bounded("drag", step_budget, move |req| {
            send_button_up(req, xid, to_x, to_y, button)
        });
        let released = worked(released.await);
        OVERLAY.send(&id, OverlayCommand::SetPressed(false));
        result.and(released)?;
        Ok(PointerRoute::Synthetic.outcome(DeliveryMode::BackgroundStrict))
    }
}

/// The press of an X11 step-by-step drag. A press that goes down after its
/// call ended is released here, in the same worker: the drag's own release
/// runs in another worker on its own X connection and can reach the app
/// first, which would leave the app's last event a press.
pub(crate) async fn press_x11_drag_start(
    budget: Duration,
    press: impl FnOnce(crate::input::Request<'_>) -> anyhow::Result<()> + Send + 'static,
    release: impl FnOnce(crate::input::Request<'_>) -> anyhow::Result<()> + Send + 'static,
) -> Result<anyhow::Result<()>, tokio::task::JoinError> {
    spawn_blocking_bounded("drag", budget, move |req| {
        press(req)?;
        if req.admit(|| ()).is_err() {
            // Releases use a fresh, unfenced connection after cancellation.
            release(crate::input::Request::default())?;
        }
        Ok(())
    })
    .await
}

#[cfg(test)]
#[tokio::test]
async fn a_late_x11_drag_press_is_followed_by_its_release() {
    // The X server answers the press only after the call timed out. The
    // drag then sends its own release, which arrives first.
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let pressed = press_x11_drag_start(
        Duration::from_millis(50),
        {
            let events = events.clone();
            move |_| {
                std::thread::sleep(Duration::from_millis(200));
                events.lock().unwrap().push("press");
                Ok(())
            }
        },
        {
            let events = events.clone();
            move |_| {
                events.lock().unwrap().push("release");
                Ok(())
            }
        },
    )
    .await
    .unwrap();
    assert!(pressed.is_err());
    events.lock().unwrap().push("release");
    tokio::time::sleep(Duration::from_millis(400)).await;
    let events = events.lock().unwrap();
    assert!(events.contains(&"press"), "{events:?}");
    assert_eq!(events.last(), Some(&"release"), "{events:?}");
}

#[cfg(test)]
#[tokio::test]
async fn a_foreground_gesture_with_modifiers_is_refused_while_an_action_runs() {
    use cua_driver_core::{os_backend::Operation, tool::Tool};
    use serde_json::json;
    let pid = u32::MAX - 40;
    let (end, ended) = tokio::sync::oneshot::channel::<()>();
    crate::atspi::native::hold_app(pid, async move {
        let _ = ended.await;
    });
    let state = crate::registry::ToolState::new();
    let click = json!({
        "pid": pid, "window_id": 1, "x": 1, "y": 1,
        "modifier": ["shift"], "delivery_mode": "foreground",
    });
    let click = state.tool(Operation::Click).invoke(click).await;
    let drag = json!({
        "pid": pid, "window_id": 1, "from_x": 1, "from_y": 1, "to_x": 2, "to_y": 2,
        "modifier": ["shift"], "delivery_mode": "foreground",
    });
    let drag = state.tool(Operation::Drag).invoke(drag).await;
    drop(end);
    for refused in [click, drag] {
        let refused = serde_json::to_value(refused).unwrap();
        let said = refused["structuredContent"].to_string();
        assert!(said.contains("app_running_element_action"), "{said}");
    }
}

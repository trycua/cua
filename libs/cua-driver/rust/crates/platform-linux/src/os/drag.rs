// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A press at one point, held until another. A background drag needs a pointer
//! of the agent's own, or a toolkit that takes synthetic events.

use super::{
    backend::Native,
    budget::foreground_budget,
    cursor,
    element::{
        desktop_input_space, local_point, parse_mouse_button, rounded, screen_point,
        screenshot_scale, window_local_to_screen,
    },
    reach,
    refuse::{input_refusal, invalid, unmodified_only, worked},
    sent::{behind, held, in_front, on_desktop, pointer_outcome},
};
use crate::{
    input::{
        self, action::spawn_blocking_bounded, delivery::BackgroundUnavailable,
        delivery::DeliveryMode, focus_guard::guarded, focus_report::with_focus_guard,
        ForegroundOptions, Request, VirtualPointerDrag,
    },
    interaction::{session_policy, ForegroundGuard, Front},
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
use cua_driver_core::os::Sent;
use cua_driver_core::{
    action_record::ActionTransport,
    desktop_state::{spawn_blocking, Window},
    drag_path::DragPath,
    os::{Aimed, DeliveryOutcome, Drag, Input, Refusal},
};
use cursor_overlay::{OverlayCommand, OVERLAY};
use std::{future::Future, time::Duration};

pub(crate) struct Aim {
    xid: u64,
    /// Ordered waypoints in the window's own pixels (always at least 2).
    local: Vec<(f64, f64)>,
    /// Where the overlay draws them.
    screen: Vec<(f64, f64)>,
    route: Route,
}

enum Route {
    /// A compositor's agent seat.
    Seat(DeliveryRoute),
    /// The nested compositor's socket.
    Inject,
    Wayland(Vec<AimedPoint>),
    X11,
    /// GTK3 on Xvfb reads XI2 events of the agent's own XTEST pointer.
    Gtk3,
}

fn map_points<T>(
    points: &[(f64, f64)],
    mut map: impl FnMut((f64, f64)) -> anyhow::Result<T>,
) -> anyhow::Result<Vec<T>> {
    points.iter().copied().map(&mut map).collect()
}

/// How long the whole gesture may take.
fn budget(drag: &Drag) -> Duration {
    foreground_budget(drag.path.step_count()) + Duration::from_millis(drag.duration_ms)
}

type Act = Aimed<Native, Drag, Aim>;

impl Native {
    pub(super) async fn send_drag(&self, input: Input<Self, Drag>) -> Sent {
        if input.desktop {
            return self.drag_screen(input).await;
        }
        let act = Aimed::prepare(self, input, Self::drag_aim, Self::drag_show).await?;
        let waypoints = self.drag_waypoints(&act);
        act.stroke(
            self,
            waypoints,
            Self::drag_front,
            Self::bg_drag,
            Self::fg_drag,
            Self::follow,
        )
        .await
    }

    async fn drag_screen(&self, input: Input<Self, Drag>) -> Result<DeliveryOutcome, Refusal> {
        let drag = input.action;
        if !drag.modifiers.is_empty() {
            if is_wayland() {
                return Err(unmodified_only(DeliveryMode::Foreground));
            }
            reach::admit_desktop_keys().await?;
        }
        let space = desktop_input_space().await?;
        let points: Vec<(i32, i32)> = drag.path.waypoints().iter().copied().map(rounded).collect();
        // The overlay draws in layout coordinates, like the input below.
        let overlay: Vec<(f64, f64)> = points
            .iter()
            .map(|&(x, y)| {
                let (x, y) = space.to_layout(x, y);
                (f64::from(x), f64::from(y))
            })
            .collect();
        let overlay_path = DragPath::through(overlay, drag.path.step_count());
        let along = self.along(cursor::key(&input.call), overlay_path, drag.duration_ms);
        let sent = spawn_blocking_bounded("desktop drag", budget(&drag), move |req| {
            let gesture = DesktopDrag {
                path: &points,
                steps: drag.path.step_count(),
                duration_ms: drag.duration_ms,
                button: parse_mouse_button(&drag.button),
                modifiers: &held(&drag.modifiers),
            };
            crate::desktop::desktop().drag_desktop(req, &space, gesture)
        });
        worked(tokio::join!(sent, along).0)?;
        Ok(on_desktop())
    }

    async fn drag_aim(&self, input: &Input<Self, Drag>) -> Result<Aim, Refusal> {
        let (pid, drag, delivery) = (input.pid, &input.action, input.call.delivery);
        let xid = input.window_id;
        let xid = xid.ok_or_else(|| invalid("a drag needs a window_id"))?;
        let plain_left = drag.modifiers.is_empty() && drag.button == "left";
        if delivery.is_foreground() && !drag.modifiers.is_empty() {
            reach::admit_keys(pid, xid).await?;
        }
        let seat = seat_input::route(delivery);
        let gtk3 = !delivery.is_foreground()
            && plain_left
            && input::gtk3_drag_available()
            && input::targeted::synthetic_input_ignored_by(pid) == Some("GTK3");
        if seat != Some(Background) {
            if is_wayland() && !drag.modifiers.is_empty() {
                return Err(unmodified_only(delivery));
            }
            reach::admit_chromium(pid, delivery)?;
            reach::admit_webkit_pointer(pid, delivery)?;
            if !gtk3 {
                reach::admit_synthetic_pointer(pid, delivery)?;
            }
            reach::admit_wayland_focus(delivery, true)?;
        }
        let local = if input.call.desktop_frame {
            let mut mapped = Vec::with_capacity(drag.path.waypoints().len());
            for point in input.waypoints(1.0) {
                mapped.push(local_point(xid, point).await?);
            }
            mapped
        } else {
            input.waypoints(screenshot_scale(&self.state, &input.call, pid, Some(xid))?)
        };
        if let Some(route) = seat {
            if !plain_left {
                let detail = "the agent seat drags only with the left button and no modifier";
                return Err(seat_input::refusal(route, detail));
            }
            if local.len() > 2 {
                let detail = "the Hyprland agent seat only supports straight two-point drags; \
                    multi-point path drags are not supported by its plugin protocol";
                return Err(seat_input::refusal(route, detail));
            }
            if route == Foreground {
                seat_input::foreground_available()?;
            }
        }
        if seat.is_none() && !is_wayland() {
            let local_for_screen = local.clone();
            let on_screen = move || {
                map_points(&local_for_screen, |(x, y)| {
                    window_local_to_screen(xid, x, y)
                })
            };
            return Ok(Aim {
                xid,
                local,
                screen: worked(spawn_blocking(on_screen).await)?,
                route: if gtk3 { Route::Gtk3 } else { Route::X11 },
            });
        }
        let on_output = |point| {
            let (x, y) = rounded(point);
            window_local_to_output(xid, x, y)
        };
        let aimed = map_points(&local, on_output).map_err(input_refusal)?;
        let screen = aimed
            .iter()
            .map(|end| (f64::from(end.point.0), f64::from(end.point.1)))
            .collect();
        let route = match seat {
            Some(route) => Route::Seat(route),
            None if is_inject_mode() => Route::Inject,
            None => Route::Wayland(aimed),
        };
        Ok(Aim {
            xid,
            local,
            screen,
            route,
        })
    }

    async fn drag_show(&self, act: &Act) {
        // The overlay follows a seat drag once it is under way.
        if matches!(act.aim.route, Route::Seat(_)) {
            return;
        }
        let (x, y) = act.aim.screen[0];
        let (cursors, id) = (&self.state.cursor_registry, cursor::key(&act.input.call));
        OVERLAY.send(&id, OverlayCommand::PinAbove(act.aim.xid));
        cursors.show(&id);
        cursors.follow(&id, x, y);
        cursors.click(&id, x, y);
    }

    fn drag_front(&self, act: &Act) -> Option<Front> {
        if matches!(act.aim.route, Route::Seat(_) | Route::Inject) {
            return None;
        }
        let window = Window {
            pid: act.input.pid,
            id: act.aim.xid,
        };
        let (options, mode) = (ForegroundOptions::pointer(), session_policy().gesture);
        Some(Front::new(window, options, mode, budget(&act.input.action)))
    }
}

impl Native {
    fn drag_waypoints(&self, act: &Act) -> Vec<(f64, f64)> {
        let foreground = act.input.call.delivery.is_foreground();
        match act.aim.route {
            Route::X11 if !foreground && !input::real_pointer_input_available() => {
                act.aim.local.clone()
            }
            Route::Seat(_) | Route::Inject => act.aim.local.clone(),
            _ => act.aim.screen.clone(),
        }
    }

    fn follow(&self, act: &Act, _path: DragPath) -> impl Future<Output = ()> + Send + 'static {
        let id = cursor::key(&act.input.call);
        let screen_path =
            DragPath::through(act.aim.screen.clone(), act.input.action.path.step_count());
        self.along(id, screen_path, act.input.action.duration_ms)
    }

    async fn bg_drag(&self, act: Act, path: &DragPath) -> Result<DeliveryOutcome, Refusal> {
        match act.aim.route {
            Route::Seat(route) => self.seat_drag(act, route).await,
            Route::Inject => self.inject_drag(act).await,
            // Taken to the front already if it could be.
            Route::Wayland(_) => Err(BackgroundUnavailable::FocusedInputOnly.refusal()),
            Route::X11 if !input::real_pointer_input_available() => {
                self.posted_drag(act, path.clone()).await
            }
            Route::X11 | Route::Gtk3 => self.own_pointer_drag(act).await,
        }
    }

    /// Press, motion and release as one virtual-pointer (wlroots), libei
    /// (GNOME/KDE) or XTest sequence.
    fn fg_drag(
        &self,
        front: &ForegroundGuard,
        act: &Act,
        path: &DragPath,
    ) -> Result<DeliveryOutcome, Refusal> {
        let (drag, aim) = (&act.input.action, &act.aim);
        let button = parse_mouse_button(&drag.button);
        let sent = front.run(|req| {
            if let Route::Wayland(ref points) = aim.route {
                let steps = drag.path.step_count() as u32;
                crate::wayland::drag(req, aim.xid, points, steps, drag.duration_ms, button)?;
                return Ok(ActionTransport::LinuxWaylandVirtualPointer);
            }
            input::send_drag_path_xtest_desktop_with_modifiers(
                req,
                path,
                button,
                drag.duration_ms,
                &held(&drag.modifiers),
            )?;
            Ok(ActionTransport::LinuxXTest)
        });
        sent.map(in_front).map_err(input_refusal)
    }
}

impl Native {
    /// The drawn cursor moving along with a drag.
    fn along(
        &self,
        cursor_id: String,
        path: DragPath,
        duration_ms: u64,
    ) -> impl Future<Output = ()> + Send + 'static {
        let cursors = self.state.cursor_registry.clone();
        async move {
            cursors.show(&cursor_id);
            cursors.drag_path(&cursor_id, &path, duration_ms).await;
        }
    }

    async fn seat_drag(&self, act: Act, route: DeliveryRoute) -> Result<DeliveryOutcome, Refusal> {
        let Aimed { input, aim } = act;
        let (window, from, to) = ((input.pid, aim.xid), aim.local[0], aim.local[1]);
        let owner = input.call.named_cursor().map(str::to_owned);
        let drag = Action::Drag {
            from,
            to,
            duration_ms: input.action.duration_ms,
        };
        let (started, acknowledged) = tokio::sync::oneshot::channel();
        let (_cancellation, mut dispatch) = seat_input::spawn(&input.call, route, move |cancel| {
            agent_seat::execute(owner, window, drag.into(), route, Some(started), cancel)
        })?;
        // Do not animate a drag that was refused. The compositor starts
        // the overlay clock only after accepting and pressing the button.
        let acknowledged = acknowledged.await.is_ok();
        let result = if acknowledged {
            let id = cursor::key(&input.call);
            let (x, y) = aim.screen[0];
            self.state.cursor_registry.follow(&id, x, y);
            let screen_path = DragPath::through(aim.screen, input.action.path.step_count());
            tokio::select! {
                result = &mut dispatch => result,
                () = self.along(id, screen_path, input.action.duration_ms) => dispatch.await,
            }
        } else {
            dispatch.await
        };
        seat_input::finished(route, result, acknowledged)
    }

    async fn inject_drag(&self, act: Act) -> Result<DeliveryOutcome, Refusal> {
        let Aimed { input, aim } = act;
        let (pid, drag, local) = (input.pid, input.action, aim.local);
        let screen_path = DragPath::through(aim.screen, drag.path.step_count());
        let along = self.along(cursor::key(&input.call), screen_path, drag.duration_ms);
        let sent = spawn_blocking_bounded("drag", budget(&drag), move |req| {
            let button = parse_mouse_button(&drag.button);
            let (duration_ms, steps) = (drag.duration_ms, drag.path.step_count());
            crate::wayland::inject_drag(req, pid, local, duration_ms, steps, button)
        });
        worked(tokio::join!(sent, along).0)?;
        let transport = ActionTransport::LinuxCuaCompositorInject;
        Ok(DeliveryOutcome::sent(transport, input.call.delivery))
    }

    /// A separate master pointer of the agent's own. Xorg feeds it from a
    /// uinput slave, GTK3 on Xvfb from its own XTEST slave.
    async fn own_pointer_drag(&self, act: Act) -> Result<DeliveryOutcome, Refusal> {
        let Aimed { input, aim } = act;
        let (pid, drag, id) = (input.pid, input.action, cursor::key(&input.call));
        let gtk3 = matches!(aim.route, Route::Gtk3);
        let gesture = VirtualPointerDrag {
            target_window: aim.xid,
            button: parse_mouse_button(&drag.button),
            path: aim.screen.iter().copied().map(rounded).collect(),
            duration_ms: drag.duration_ms,
            steps: drag.path.step_count(),
        };
        OVERLAY.send(&id, OverlayCommand::SetPressed(true));
        let session = id.clone();
        let sent = spawn_blocking_bounded("drag", budget(&drag), move |req| {
            guarded(req, Some(pid), || {
                if gtk3 {
                    input::send_gtk3_drag(req, pid, &session, &gesture)
                } else {
                    input::send_virtual_pointer_drag(req, &session, &gesture)
                }
            })
        })
        .await;
        OVERLAY.send(&id, OverlayCommand::SetPressed(false));
        let (effect, guard) = worked(sent)?;
        let (x, y) = *aim.screen.last().unwrap_or(&aim.screen[0]);
        self.state.cursor_registry.follow(&id, x, y);
        Ok(with_focus_guard(pointer_outcome(&effect), guard.as_ref()))
    }

    /// Legacy target-addressed XSendEvent gesture (headless servers / no
    /// uinput): only core-protocol toolkits accept it.
    async fn posted_drag(&self, act: Act, path: DragPath) -> Result<DeliveryOutcome, Refusal> {
        use input::{send_button_down, send_button_up, send_motion};
        let Aimed { input, aim } = act;
        if synthetic_pointer_is_dropped(input.pid) {
            return Err(BackgroundUnavailable::FocusedInputOnly.refusal());
        }
        let (xid, id) = (aim.xid, cursor::key(&input.call));
        let button = parse_mouse_button(&input.action.button);
        let step_budget = foreground_budget(0);
        let (from_x, from_y) = rounded(aim.local[0]);
        let (to_x, to_y) = rounded(*aim.local.last().unwrap_or(&aim.local[0]));
        OVERLAY.send(&id, OverlayCommand::SetPressed(true));
        let pressed = press_x11_drag_start(
            step_budget,
            move |req| send_button_down(req, xid, from_x, from_y, button),
            move |req| send_button_up(req, xid, from_x, from_y, button),
        );
        let mut result = worked(pressed.await);
        if result.is_ok() {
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
                    self.state.cursor_registry.follow(&id, x, y);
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
        Ok(behind(ActionTransport::LinuxXSendEvent))
    }
}

/// The press of an X11 step-by-step drag. A press that goes down after its
/// call ended is released here, in the same worker: the drag's own release
/// runs in another worker on its own X connection and can reach the app
/// first, which would leave the app's last event a press.
pub(crate) async fn press_x11_drag_start(
    budget: Duration,
    press: impl FnOnce(Request<'_>) -> anyhow::Result<()> + Send + 'static,
    release: impl FnOnce(Request<'_>) -> anyhow::Result<()> + Send + 'static,
) -> Result<anyhow::Result<()>, tokio::task::JoinError> {
    spawn_blocking_bounded("drag", budget, move |req| {
        press(req)?;
        if req.admit(|| ()).is_err() {
            // Releases use a fresh, unfenced connection after cancellation.
            release(Request::default())?;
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
    use cua_driver_core::wire::Operation;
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

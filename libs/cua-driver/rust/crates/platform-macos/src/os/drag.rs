// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Press at one point, move in equal steps, release at the other. Background events are routed to
//! the window, or to an Electron app's main process; the foreground moves the real pointer.

use super::{
    cover,
    cursor::{pointer_location, resolve_cursor_key},
    foreground::{self, Front, Guard},
    guarded::{changes_since, run_input, BackgroundPixelFocus, KnownTarget},
    helper_surface::Hit,
    pixel_route::{self, PointerGesture},
    px_frame,
    refuse::{bad_argument, needs_window},
    window_target::native_window_id,
    Native,
};
use crate::{
    apps,
    input::{
        electron_drag::{
            electron_drag_js, parse_electron_drag_reply, ElectronDragReply, ElectronDragSpec,
        },
        mouse::{self, button_named, drag_background, drag_foreground, Aim, BackgroundDragOutcome},
        skylight::ForegroundTarget,
    },
    key_focus_guard::{stacked, KEY_FOCUS},
    window_change_detector::WindowChangeDetector,
    windows::OnScreenWindows,
};
use cua_driver_core::os::Sent;
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery},
    command::brief_foreground_allowed,
    desktop_state::{desktop, spawn_blocking, UndoWatch},
    interactive_input::PointerButton,
    os::{Aimed, DeliveryOutcome, Drag, Effect, Input, Refusal},
};
use cursor_overlay::{OverlayCommand, OVERLAY};
use std::sync::Arc;

/// Ordered waypoints of the drag, in one exact window unless it is on the desktop.
#[derive(Clone)]
pub(crate) struct DragAim {
    window: u32,
    waypoints: Vec<Aim>,
    button: PointerButton,
    windows: OnScreenWindows,
}

impl DragAim {
    fn from(&self) -> Aim {
        self.waypoints[0]
    }

    fn to(&self) -> Aim {
        *self
            .waypoints
            .last()
            .expect("DragAim always holds at least two waypoints")
    }
}

/// Post the gesture with `send` while the agent cursor goes along, pressed.
fn posted<T>(
    os: &Native,
    Aimed { input, aim }: &Act,
    send: impl FnOnce(mouse::Drag<'_>, &mut dyn FnMut(f64, f64)) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let (drag, key) = (&input.action, resolve_cursor_key(&input.call));
    let modifiers: Vec<&str> = drag.modifiers.iter().map(String::as_str).collect();
    let gesture = mouse::Drag {
        waypoints: aim.waypoints.clone(),
        duration_ms: drag.duration_ms,
        steps: drag.path.step_count(),
        modifiers: &modifiers,
        button: aim.button,
    };
    let cursors = &os.state.cursor_registry;
    OVERLAY.send(&key, OverlayCommand::SetPressed(true));
    let sent = send(gesture, &mut |x, y| cursors.follow(&key, x, y));
    OVERLAY.send(&key, OverlayCommand::SetPressed(false));
    apps::invalidate_frontmost_pid_cache();
    sent
}

fn button(drag: &Drag) -> Result<PointerButton, Refusal> {
    button_named(&drag.button)
        .ok_or_else(|| bad_argument(format!("\"{}\" is not left, right or middle", drag.button)))
}

type Act = Aimed<Native, Drag, DragAim>;

impl Native {
    pub(super) async fn send_drag(&self, input: Input<Self, Drag>) -> Sent {
        if input.desktop {
            return self.drag_screen(input).await;
        }
        let act = Aimed::prepare(self, input, Self::drag_aim, Self::drag_show).await?;
        let (session, pid) = (act.input.call.session().map(str::to_owned), act.input.pid);
        let window = act.input.window_id.and_then(|id| u32::try_from(id).ok());
        let sent = act
            .deliver(self, Self::drag_front, Self::bg_drag, Self::fg_drag)
            .await?;
        let clicked = &self.state.clicked;
        clicked.clicked(session.as_deref(), pid as i32, window, None);
        Ok(sent)
    }

    async fn drag_screen(&self, input: Input<Self, Drag>) -> Result<DeliveryOutcome, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        self.state.clicked.screen_used(input.call.session());
        let button = button(&input.action)?;
        let points = input.action.path.waypoints().to_vec();
        let to = *points.last().expect("drag has at least two waypoints");
        cover::check("drag", &input.call, points.clone()).await?;
        let aim = DragAim {
            window: 0,
            waypoints: points
                .into_iter()
                .map(|(x, y)| Aim::desktop(x, y))
                .collect(),
            button,
            windows: OnScreenWindows::default(),
        };
        let (os, prompt) = (self.clone(), input.call.prompt);
        let act = Aimed { input, aim };
        run_input(move || {
            posted(&os, &act, |gesture, observe| {
                drag_foreground(prompt, gesture, observe, &|| Ok(()))
            })
        })
        .await?;
        Ok(DeliveryOutcome::untargeted(ActionTransport::MacosCgEventHid).at(to.0, to.1))
    }

    async fn drag_aim(&self, input: &Input<Self, Drag>) -> Result<DragAim, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let button = button(&input.action)?;
        let pid = input.pid as i32;
        let wid = native_window_id(input.window_id)?.ok_or_else(needs_window)?;
        let ratio = self.screenshot_scale(&input.call, pid, Some(wid))?;
        let (frame, _) = px_frame::resolve_for(input.call.delivery, pid, wid).await?;
        let waypoints: Vec<Aim> = input
            .waypoints(ratio)
            .map(|(x, y)| {
                let (screen, local) = frame.to_screen(x, y);
                Aim::in_window(wid, screen, local)
            })
            .collect();
        let mut windows = OnScreenWindows::default();
        if input.call.delivery.is_background() {
            // A toolkit that reads the hardware pointer (Tk) or drops routed
            // mouse events (LibreOffice VCL) cannot take a background gesture.
            pixel_route::resolve(pid, Some(wid), PointerGesture::Other).await?;
            let (x, y) = waypoints[0].screen;
            windows = cover::refuse_point_under_own_popup(pid, wid, x, y, windows).await?;
            // What takes the button down gets the whole gesture.
            let hit = Hit::at(input.call.prompt, (pid, wid), (x, y)).await?;
            hit.refuse_mouse((pid, wid))?;
        } else if let [from, .., to] = waypoints[..] {
            cover::admit_points((pid, wid), &frame.bounds, vec![from.screen, to.screen]).await?;
        }
        Ok(DragAim {
            window: wid,
            waypoints,
            button,
            windows,
        })
    }

    async fn drag_show(&self, Aimed { input, aim }: &Act) {
        let key = resolve_cursor_key(&input.call);
        let (x, y) = aim.from().screen;
        OVERLAY.send(&key, OverlayCommand::PinAbove(aim.window.into()));
        self.state.cursor_registry.aim(&key, x, y);
    }

    fn drag_front(&self, act: &Act) -> Option<Front> {
        Some(Front::Window {
            target: ForegroundTarget {
                pid: act.input.pid as i32,
                window: act.aim.window,
                hid: true,
                owner_verified: false,
            },
            undo_others: true,
            windows: OnScreenWindows::default(),
        })
    }
}

impl Native {
    /// The target may become active without raising; anything else that takes the focus is undone.
    async fn bg_drag(&self, mut act: Act) -> Result<DeliveryOutcome, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let (pid, wid) = (act.input.pid as i32, act.aim.window);
        if crate::browser::is_electron(pid) {
            return self.electron_drag(act).await;
        }
        let key = resolve_cursor_key(&act.input.call);
        let prior_front = KEY_FOCUS.prior();
        let undo = UndoWatch::arm();
        let mut windows = std::mem::take(&mut act.aim.windows);
        let snapshot = WindowChangeDetector::snapshot_allowing_activation_with_windows(
            prior_front,
            pid,
            &mut windows,
        );
        // Keep the user's key focus if the gesture opens a menu, and make the target window key.
        let cursor_key = key.clone();
        let entered = spawn_blocking(move || {
            let stack = windows.as_deref().map(stacked);
            let key_focus = KEY_FOCUS.protect(pid, stack.as_ref());
            let (target, known) = ((pid, wid), KnownTarget::default());
            BackgroundPixelFocus::enter(undo, target, prior_front, known, &cursor_key, &mut windows)
                .map(|focus| (key_focus, focus))
        });
        let (key_focus, focus) = entered.await.map_err(Refusal::task)??;
        let act = Arc::new(act);
        let (os, sending) = (self.clone(), Arc::clone(&act));
        let dragged = run_input(move || {
            posted(&os, &sending, |gesture, observe| {
                routed_drag(pid, gesture, observe)
            })
        })
        .await;
        focus.restore().await;
        let changes = changes_since(snapshot).await;
        OVERLAY.send(&key, OverlayCommand::PinAbove(wid.into()));
        drop(key_focus);

        let ((x, y), mode) = (act.aim.to().screen, act.input.call.delivery);
        let sent = DeliveryOutcome::sent(ActionTransport::MacosCgEventPid, mode).at(x, y);
        match dragged? {
            BackgroundDrag::Gesture => Ok(changes.after(sent)),
            BackgroundDrag::SessionDropped => Ok(changes.after(
                sent.detail("a macOS drag-and-drop session started and ended at the drop point"),
            )),
            BackgroundDrag::SessionOpen
                if brief_foreground_allowed() && mode.allows_escalation() =>
            {
                self.brief_foreground_drag(act, prior_front).await
            }
            BackgroundDrag::SessionOpen => Err(Refusal::background(
                "the drag started a drag-and-drop session, which follows the real pointer, so \
                 nothing was dropped at the end point",
            )
            .reason("drag_and_drop_session")
            .effect(Effect::Uncertain)
            .target(pid as u32, u64::from(wid))),
        }
    }

    fn fg_drag(&self, front: &Guard, act: &Act) -> Result<DeliveryOutcome, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        self.real_drag(front, act).map_err(Refusal::from)
    }
}

impl Native {
    fn real_drag(&self, front: &Guard, act: &Act) -> anyhow::Result<DeliveryOutcome> {
        let (pid, prompt) = (act.input.pid as i32, act.input.call.prompt);
        let (from, to) = (act.aim.from().screen, act.aim.to().screen);
        // The release goes to whatever is under it, so the drop point must be
        // the window's as well. A security prompt over either keeps its refusal.
        front.await_reachable(prompt, from)?;
        front.await_reachable(prompt, to)?;
        let reachable = || -> anyhow::Result<()> {
            front.prove_reachable(from)?;
            front.prove_reachable(to)
        };
        front.send(|| {
            posted(self, act, |gesture, observe| {
                drag_foreground(prompt, gesture, observe, &reachable)
            })?;
            // Hold the front until AppKit finishes the drop: restoring the
            // previous app while the session is still open cancels it.
            await_drag_session_end(pid);
            Ok(())
        })?;
        let key = resolve_cursor_key(&act.input.call);
        OVERLAY.send(&key, OverlayCommand::PinAbove(act.aim.window.into()));
        let (x, y) = act.aim.to().screen;
        let mode = ActualDelivery::Foreground;
        Ok(DeliveryOutcome::sent(ActionTransport::MacosCgEventHid, mode).at(x, y))
    }

    /// The operator allowed a brief foreground step (#5478) and the background drag started a
    /// native drag session, which macOS tracks with the real pointer: repeat only this drag in
    /// front.
    async fn brief_foreground_drag(
        &self,
        act: Arc<Act>,
        prior_front: Option<i32>,
    ) -> Result<DeliveryOutcome, Refusal> {
        let (pid, os) = (act.input.pid, self.clone());
        let brief = move || {
            let pointer = pointer_location();
            let sent = foreground::acquire(os.drag_front(&act).expect("a drag names a window"))
                .and_then(|front| {
                    let sent = os.real_drag(&front, &act).map_err(Refusal::from)?;
                    let after = front.after();
                    drop(front);
                    Ok(after(sent))
                });
            // The drag leaves the pointer on the drop point; this step
            // promised to hand it back, so put it where the user left it.
            if let Some((x, y)) = pointer {
                let _ = mouse::move_cursor_desktop(x, y);
            }
            let front_back = prior_front.is_none() || apps::frontmost_pid_fresh() == prior_front;
            let pointer_back = pointer
                .zip(pointer_location())
                .is_none_or(|((bx, by), (ax, ay))| (bx - ax).hypot(by - ay) <= 1.0);
            (sent, front_back, pointer_back)
        };
        let (sent, front_back, pointer_back) =
            spawn_blocking(brief).await.map_err(Refusal::task)?;
        tracing::info!(
            pid,
            front_back,
            pointer_back,
            ok = sent.is_ok(),
            "brief foreground drag"
        );
        let left = match (front_back, pointer_back) {
            (true, true) => ", and gave both back",
            (false, true) => ", and the app the user had in front did not come back",
            (true, false) => ", and the pointer is not where the user left it",
            (false, false) => ", and neither is back as the user left it",
        };
        let step = format!(
            "The background drop was impossible, so this took the front and the real pointer for \
             a moment{left}."
        );
        match sent {
            Ok(sent) => Ok(sent.note(step)),
            Err(refusal) => Err(refusal.beside(step)),
        }
    }

    /// Background drag through an Electron app's main process. Chromium reads held buttons from the
    /// hardware state, which a routed press does not change, so a page would lose the drop.
    async fn electron_drag(&self, Aimed { input, aim }: Act) -> Result<DeliveryOutcome, Refusal> {
        let key = resolve_cursor_key(&input.call);
        let waypoints: Vec<(f64, f64)> = aim
            .waypoints
            .iter()
            .map(|aim| aim.window.map_or(aim.screen, |(_, local)| local))
            .collect();
        let (x, y) = aim.to().screen;
        let spec = ElectronDragSpec {
            window_id: aim.window,
            waypoints,
            steps: input.action.path.step_count(),
            duration_ms: input.action.duration_ms,
            button: aim.button,
            modifiers: input.action.modifiers,
        };
        OVERLAY.send(&key, OverlayCommand::SetPressed(true));
        let js = electron_drag_js(&spec);
        let reply = crate::browser::execute_main(&js, input.pid as i32).await;
        let done = reply.as_deref().ok().and_then(parse_electron_drag_reply);
        if matches!(done, Some(ElectronDragReply::Delivered { .. })) {
            self.state.cursor_registry.aim(&key, x, y);
        }
        OVERLAY.send(&key, OverlayCommand::SetPressed(false));
        let why = match (done, reply) {
            (
                Some(ElectronDragReply::Delivered {
                    route, html5_drop, ..
                }),
                _,
            ) => {
                let dropped = if html5_drop {
                    "; an HTML5 drag and drop was dropped at the end point"
                } else {
                    ""
                };
                // Chromium trusted input via CDP Input or sendInputEvent.
                let transport = ActionTransport::BrowserCdpInputMouse;
                return Ok(DeliveryOutcome::sent(transport, ActualDelivery::Background)
                    .at(x, y)
                    .detail(format!("through the app's main process ({route}){dropped}")));
            }
            (Some(ElectronDragReply::Refused { reason }), _) => reason,
            (_, Err(error)) => error.to_string(),
            (_, Ok(text)) => format!("unexpected inspector reply: {text}"),
        };
        Err(
            Refusal::background(format!("the Electron main process took no drag: {why}"))
                .reason("electron_main_process_unavailable"),
        )
    }
}

/// What a window-scoped drag did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BackgroundDrag {
    /// The gesture ran its path with no drag-and-drop session (or ran in the
    /// foreground).
    Gesture,
    /// A drag-and-drop session started and ended while the gesture held the
    /// drop point, so it dropped there.
    SessionDropped,
    /// A drag-and-drop session started and was still showing when the gesture
    /// released, or showed only after it: no drop at the requested point.
    SessionOpen,
}

/// Post the gesture to the window and see whether it dropped where it ends. AppKit ends a drag
/// session started by routed events soon after it starts, so the gesture holds the drop point until
/// the drag image is gone. A session that outlives the hold did not drop there.
fn routed_drag(
    pid: i32,
    gesture: mouse::Drag<'_>,
    observe: impl FnMut(f64, f64),
) -> anyhow::Result<BackgroundDrag> {
    let before = drag_image_windows(pid);
    let session_open = || !drag_image_windows(pid).is_subset(&before);
    Ok(
        match drag_background(pid, gesture, observe, session_open)? {
            BackgroundDragOutcome::DragSession { ended: false } => BackgroundDrag::SessionOpen,
            BackgroundDragOutcome::DragSession { ended: true } => BackgroundDrag::SessionDropped,
            // A session that showed only after the release is sliding its image
            // back: nothing dropped.
            BackgroundDragOutcome::Completed if session_open() => BackgroundDrag::SessionOpen,
            BackgroundDragOutcome::Completed => BackgroundDrag::Gesture,
        },
    )
}

/// Wait (up to 2 s) until `pid` shows no drag image and its main thread ended the session.
fn await_drag_session_end(pid: i32) {
    // The HID release has already had its own 100 ms to drain.
    // Only a visible drag image needs the additional drop settle.
    if drag_image_windows(pid).is_empty() {
        return;
    }
    let ms = std::time::Duration::from_millis;
    desktop().poll(std::time::Instant::now() + ms(2000), ms(25), || {
        drag_image_windows(pid).is_empty().then_some(())
    });
    // AppKit takes the image away as the drop ends, on the thread that then
    // ends the session.
    crate::ax::bindings::main_thread_turn(pid, ms(150));
}

/// `kCGDraggingWindowLevel`: AppKit shows the image of a live (or sliding
/// back) drag-and-drop session in a window of the source app at this level.
const DRAGGING_WINDOW_LEVEL: i32 = 500;

fn drag_image_windows(pid: i32) -> std::collections::HashSet<u32> {
    crate::windows::pid_on_screen_windows_any_layer(pid)
        .into_iter()
        .filter(|window| window.layer == DRAGGING_WINDOW_LEVEL)
        .map(|window| window.window_id)
        .collect()
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Press at one point, move in equal steps, release at the other. Background events are routed to
//! the window, or to an Electron app's main process; the foreground moves the real pointer.

use super::{
    cover,
    cursor::{pointer_location, resolve_cursor_key},
    foreground::{self, Front, Guard},
    guarded::{run_input, BackgroundPixelFocus, KnownTarget},
    native::Native,
    pixel_route::{self, PointerGesture},
    px_frame,
    refuse::{bad_argument, needs_window},
    screen::desktop_screenshot_point,
    window_target::native_window_id,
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
use async_trait::async_trait;
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery},
    delivery::brief_foreground_allowed,
    desktop_state::{desktop, spawn_blocking, UndoWatch},
    drag_path::DragPath,
    interactive_input::PointerButton,
    os_backend::{Aimed, DeliveryOutcome, Drag, Drags, Effect, Input, Perform, Refusal},
};
use cursor_overlay::{OverlayCommand, OVERLAY};
use std::sync::Arc;

/// Both ends of the drag, in one exact window unless it is on the desktop.
#[derive(Clone)]
pub(crate) struct DragAim {
    window: u32,
    from: Aim,
    to: Aim,
    button: PointerButton,
    windows: OnScreenWindows,
}

/// Post the gesture with `send` while the agent cursor goes along, pressed.
fn posted<T>(
    os: &Native,
    Aimed { input, aim }: &Aimed<Native, Drag>,
    send: impl FnOnce(mouse::Drag<'_>, &mut dyn FnMut(f64, f64)) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let (drag, key) = (&input.action, resolve_cursor_key(&input.call));
    let modifiers: Vec<&str> = drag.modifiers.iter().map(String::as_str).collect();
    let gesture = mouse::Drag {
        from: aim.from,
        to: aim.to,
        duration_ms: drag.duration_ms,
        steps: drag.steps,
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

#[async_trait]
impl Perform<Drag> for Native {
    type Aim = DragAim;

    async fn on_screen(&self, input: Input<Self, Drag>) -> Result<DeliveryOutcome, Refusal> {
        let button = button(&input.action)?;
        let [from, to] = input.ends(1.0).map(|(x, y)| desktop_screenshot_point(x, y));
        cover::check("drag", &input.call, vec![from, to]).await?;
        let aim = DragAim {
            window: 0,
            from: Aim::desktop(from.0, from.1),
            to: Aim::desktop(to.0, to.1),
            button,
            windows: OnScreenWindows::default(),
        };
        let (os, prompt) = (self.clone(), input.call.prompt);
        let act = Aimed { input, aim };
        run_input(move || {
            let prior_cursor = mouse::saved_cursor();
            let last_point = std::rc::Rc::new(std::cell::Cell::new(None));
            let result = posted(&os, &act, |gesture, observe| {
                let tracked = last_point.clone();
                let observe = move |x, y| {
                    tracked.set(Some((x, y)));
                    observe(x, y);
                };
                drag_foreground(prompt, gesture, observe)
            });
            if let Some(prior) = prior_cursor {
                let (lx, ly) = last_point.get().unwrap_or(from);
                mouse::restore_cursor_if_unmoved(
                    prior,
                    core_graphics::geometry::CGPoint::new(lx, ly),
                );
            }
            result
        })
        .await?;
        Ok(DeliveryOutcome::untargeted(ActionTransport::MacosCgEventHid).at(to.0, to.1))
    }

    async fn aim(&self, input: &Input<Self, Drag>) -> Result<DragAim, Refusal> {
        let button = button(&input.action)?;
        let pid = input.pid as i32;
        let wid = native_window_id(input.window_id)?.ok_or_else(needs_window)?;
        let ratio = self.screenshot_scale(&input.call, pid, Some(wid))?;
        let (frame, _) = px_frame::resolve_or_refuse(pid, wid).await?;
        let [from, to] = input.ends(ratio).map(|(x, y)| {
            let (screen, local) = frame.to_screen(x, y);
            Aim::in_window(wid, screen, local)
        });
        let mut windows = OnScreenWindows::default();
        if input.call.delivery.is_background() {
            // A toolkit that reads the hardware pointer (Tk) or drops routed
            // mouse events (LibreOffice VCL) cannot take a background gesture.
            pixel_route::resolve(pid, Some(wid), PointerGesture::Other).await?;
            let (x, y) = from.screen;
            windows = cover::refuse_point_under_own_popup(pid, wid, x, y, windows).await?;
        }
        Ok(DragAim {
            window: wid,
            from,
            to,
            button,
            windows,
        })
    }

    async fn show(&self, Aimed { input, aim }: &Aimed<Self, Drag>) {
        let key = resolve_cursor_key(&input.call);
        let (x, y) = aim.from.screen;
        OVERLAY.send(&key, OverlayCommand::PinAbove(aim.window.into()));
        self.state.cursor_registry.aim(&key, x, y);
    }

    fn front(&self, act: &Aimed<Self, Drag>) -> Option<Front> {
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

#[async_trait]
impl Drags for Native {
    fn drag_ends(&self, act: &Aimed<Self, Drag>) -> [(f64, f64); 2] {
        [act.aim.from.screen, act.aim.to.screen]
    }

    /// The target may become active without raising; anything else that takes the focus is undone.
    async fn bg_drag(
        &self,
        mut act: Aimed<Self, Drag>,
        _path: &DragPath,
    ) -> Result<DeliveryOutcome, Refusal> {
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
        let stack = windows.as_deref().map(stacked);
        let key_focus = spawn_blocking(move || KEY_FOCUS.protect(pid, stack.as_ref()))
            .await
            .ok()
            .flatten();
        let known = KnownTarget::default();
        let focus =
            BackgroundPixelFocus::enter(undo, (pid, wid), prior_front, known, &key, windows)
                .await?;
        let act = Arc::new(act);
        let (os, sending) = (self.clone(), Arc::clone(&act));
        let dragged = run_input(move || {
            posted(&os, &sending, |gesture, observe| {
                routed_drag(pid, gesture, observe)
            })
        })
        .await;
        focus.restore().await;
        let changes = snapshot.detect_async().await;
        apps::invalidate_frontmost_pid_cache();
        OVERLAY.send(&key, OverlayCommand::PinAbove(wid.into()));
        drop(key_focus);

        let ((x, y), mode) = (act.aim.to.screen, act.input.call.delivery);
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

    fn fg_drag(
        &self,
        front: &Guard,
        act: &Aimed<Self, Drag>,
        _path: &DragPath,
    ) -> Result<DeliveryOutcome, Refusal> {
        self.real_drag(front, act).map_err(Refusal::from)
    }
}

impl Native {
    fn real_drag(&self, front: &Guard, act: &Aimed<Self, Drag>) -> anyhow::Result<DeliveryOutcome> {
        let (pid, prompt) = (act.input.pid as i32, act.input.call.prompt);
        front.send(|| {
            let prior_cursor = mouse::saved_cursor();
            let last_point = std::rc::Rc::new(std::cell::Cell::new(None));
            let result = posted(self, act, |gesture, observe| {
                let tracked = last_point.clone();
                let observe = move |x, y| {
                    tracked.set(Some((x, y)));
                    observe(x, y);
                };
                drag_foreground(prompt, gesture, observe)
            });
            // Hold the front until AppKit finishes the drop: restoring the
            // previous app while the session is still open cancels it.
            if result.is_ok() {
                await_drag_session_end(pid);
            }
            if let Some(prior) = prior_cursor {
                let (lx, ly) = last_point.get().unwrap_or(act.aim.from.screen);
                mouse::restore_cursor_if_unmoved(
                    prior,
                    core_graphics::geometry::CGPoint::new(lx, ly),
                );
            }
            result
        })?;
        let key = resolve_cursor_key(&act.input.call);
        OVERLAY.send(&key, OverlayCommand::PinAbove(act.aim.window.into()));
        let (x, y) = act.aim.to.screen;
        let mode = ActualDelivery::Foreground;
        Ok(DeliveryOutcome::sent(ActionTransport::MacosCgEventHid, mode).at(x, y))
    }

    /// The operator allowed a brief foreground step (#5478) and the background drag started a
    /// native drag session, which macOS tracks with the real pointer: repeat only this drag in
    /// front.
    async fn brief_foreground_drag(
        &self,
        act: Arc<Aimed<Self, Drag>>,
        prior_front: Option<i32>,
    ) -> Result<DeliveryOutcome, Refusal> {
        let (pid, os) = (act.input.pid, self.clone());
        let brief = move || {
            let pointer = pointer_location();
            let sent = foreground::acquire(os.front(&act).expect("a drag names a window"))
                .and_then(|front| {
                    let sent = os.real_drag(&front, &act).map_err(Refusal::from)?;
                    let after = cua_driver_core::os_backend::Foreground::after(&front);
                    drop(front);
                    Ok(after(sent))
                });
            // On isolated desktops the inner foreground drag already restores
            // the pointer unless the user moved it. If the pointer is still
            // sitting at the drop point (for instance under `--foreground` host
            // mode), restore it here without yanking back a cursor the user
            // physically moved.
            if let Some((x, y)) = pointer {
                let (dx, dy) = act.aim.to.screen;
                mouse::restore_cursor_if_unmoved(
                    core_graphics::geometry::CGPoint::new(x, y),
                    core_graphics::geometry::CGPoint::new(dx, dy),
                );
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
    async fn electron_drag(
        &self,
        Aimed { input, aim }: Aimed<Self, Drag>,
    ) -> Result<DeliveryOutcome, Refusal> {
        let key = resolve_cursor_key(&input.call);
        let [from, to] =
            [&aim.from, &aim.to].map(|aim| aim.window.map_or(aim.screen, |(_, local)| local));
        let spec = ElectronDragSpec {
            window_id: aim.window,
            from,
            to,
            steps: input.action.steps,
            duration_ms: input.action.duration_ms,
            button: aim.button,
            modifiers: input.action.modifiers,
        };
        let (x, y) = aim.to.screen;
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

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Press at one point, move in equal steps, release at the other. In the
//! background the events are routed to the target window and the pointer stays
//! where it is; an Electron window takes the gesture from its main process. In
//! the foreground the real pointer makes it.

use super::{
    cover,
    cursor::{pointer_location, resolve_cursor_key},
    guarded::{run_input, BackgroundPixelFocus, KnownTarget},
    native::Native,
    pixel_route::{self, PointerGesture},
    px_frame,
    refuse::input_refusal,
    screen::desktop_screenshot_point,
    window_target::native_window_id,
};
use crate::{
    apps,
    input::{
        mouse::{self, button_named, drag_background, drag_foreground, Aim, BackgroundDragOutcome},
        skylight::{ForegroundHold, ForegroundTarget},
    },
    key_focus_guard::{stacked, KEY_FOCUS},
    window_change_detector::WindowChangeDetector,
    windows::OnScreenWindows,
};
use async_trait::async_trait;
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery},
    delivery::{brief_foreground_allowed, DeliveryMode},
    desktop_state::{desktop, spawn_blocking, UndoWatch},
    interactive_input::PointerButton,
    os_backend::{
        with_foreground, BadArgument, Caution, DeliveryOutcome, Drag, Event, Input, NoBackground,
        Note, Perform, Refusal,
    },
};
use cursor_overlay::{CursorRegistry, OverlayCommand, OVERLAY};
use std::sync::Arc;

/// Both ends of the drag in one exact window.
pub(crate) struct DragAim {
    window: u32,
    from: Aim,
    to: Aim,
    button: PointerButton,
    windows: OnScreenWindows,
}

fn button(drag: &Drag) -> Result<PointerButton, Refusal> {
    button_named(&drag.button).ok_or_else(|| {
        Refusal::failed(format!(
            "Unknown button \"{}\" — expected left, right, or middle.",
            drag.button
        ))
    })
}

fn failed(error: anyhow::Error) -> Refusal {
    input_refusal(&error).unwrap_or_else(|| Refusal::failed(format!("drag failed: {error}")))
}

#[async_trait]
impl Perform<Drag> for Native {
    type Aim = DragAim;

    async fn on_screen(&self, input: Input<Self, Drag>) -> Result<DeliveryOutcome, Refusal> {
        let button = button(&input.action)?;
        let [from, to] = input.ends(1.0).map(|(x, y)| desktop_screenshot_point(x, y));
        cover::check("drag", &input.call, vec![from, to]).await?;
        let key = resolve_cursor_key(&input.call);
        let observe = observe(self.state.cursor_registry.clone(), key.clone());
        let prompt = input.call.prompt;
        let drag = input.action;
        OVERLAY.send(&key, OverlayCommand::SetPressed(true));
        let dragged = run_input("desktop drag", move || {
            let modifiers: Vec<&str> = drag.modifiers.iter().map(String::as_str).collect();
            let gesture = mouse::Drag {
                from: Aim::desktop(from.0, from.1),
                to: Aim::desktop(to.0, to.1),
                duration_ms: drag.duration_ms,
                steps: drag.steps,
                modifiers: &modifiers,
                button,
            };
            drag_foreground(prompt, gesture, observe)
        })
        .await;
        apps::invalidate_frontmost_pid_cache();
        OVERLAY.send(&key, OverlayCommand::SetPressed(false));
        dragged?;
        Ok(DeliveryOutcome::untargeted(ActionTransport::MacosCgEventHid).at(to.0, to.1))
    }

    async fn aim(&self, input: &Input<Self, Drag>) -> Result<DragAim, Refusal> {
        let button = button(&input.action)?;
        let pid = input.pid as i32;
        let wid = native_window_id(input.window_id)?
            .ok_or(BadArgument::WindowIdRequired { tool: "drag" })?;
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
            let gesture = PointerGesture::Other;
            pixel_route::resolve(pid, false, Some(wid), Event::Drag, gesture).await?;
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

    async fn show(&self, input: &Input<Self, Drag>, aim: &DragAim) {
        let key = resolve_cursor_key(&input.call);
        let (x, y) = aim.from.screen;
        OVERLAY.send(&key, OverlayCommand::PinAbove(aim.window.into()));
        self.state.cursor_registry.aim(&key, x, y);
    }

    /// The target itself may become AppKit-active without raising; anything
    /// else that takes the focus (a drop on another app's icon, say) is
    /// reported and undone.
    async fn behind(
        &self,
        input: Input<Self, Drag>,
        mut aim: DragAim,
    ) -> Result<DeliveryOutcome, Refusal> {
        let (pid, wid) = (input.pid as i32, aim.window);
        if crate::browser::is_electron(pid) {
            return self.electron_drag(input, aim).await;
        }
        let key = resolve_cursor_key(&input.call);
        let prior_front = KEY_FOCUS.prior();
        let undo = UndoWatch::arm();
        let snapshot = WindowChangeDetector::snapshot_allowing_activation_with_windows(
            prior_front,
            pid,
            &mut aim.windows,
        );
        // As for a background pixel click: keep the user's key focus if the
        // gesture opens a menu, remember their key window, and make the target
        // window AppKit-key without raising it.
        let stack = aim.windows.as_deref().map(stacked);
        let key_focus = spawn_blocking(move || KEY_FOCUS.protect(pid, stack.as_ref()))
            .await
            .ok()
            .flatten();
        let focus = BackgroundPixelFocus::enter(
            undo,
            (pid, wid),
            prior_front,
            KnownTarget::default(),
            &key,
            std::mem::take(&mut aim.windows),
        )
        .await?;
        let observe = observe(self.state.cursor_registry.clone(), key.clone());
        let (from, to, button) = (aim.from, aim.to, aim.button);
        let drag = input.action.clone();
        OVERLAY.send(&key, OverlayCommand::SetPressed(true));
        let dragged = spawn_blocking(move || {
            let modifiers: Vec<&str> = drag.modifiers.iter().map(String::as_str).collect();
            let gesture = mouse::Drag {
                from,
                to,
                duration_ms: drag.duration_ms,
                steps: drag.steps,
                modifiers: &modifiers,
                button,
            };
            routed_drag(pid, gesture, observe)
        })
        .await;
        OVERLAY.send(&key, OverlayCommand::SetPressed(false));
        apps::invalidate_frontmost_pid_cache();
        focus.restore().await;
        let changes = snapshot.detect_async().await;
        apps::invalidate_frontmost_pid_cache();
        OVERLAY.send(&key, OverlayCommand::PinAbove(wid.into()));
        drop(key_focus);

        let (x, y) = to.screen;
        let mode = input.call.delivery;
        let sent = DeliveryOutcome::sent(ActionTransport::MacosCgEventPid, mode).at(x, y);
        match dragged.map_err(Refusal::task)?.map_err(failed)? {
            BackgroundDrag::Gesture => Ok(changes.after(sent)),
            BackgroundDrag::SessionDropped => Ok(changes.after(
                sent.detail("a macOS drag-and-drop session started and ended at the drop point"),
            )),
            BackgroundDrag::SessionOpen
                if brief_foreground_allowed() && mode.allows_escalation() =>
            {
                self.brief_foreground_drag(input, wid, prior_front).await
            }
            BackgroundDrag::SessionOpen => Err(NoBackground::DragSession {
                pid: pid as u32,
                window: wid.into(),
            }
            .into()),
        }
    }

    async fn in_front(
        &self,
        input: Input<Self, Drag>,
        aim: DragAim,
    ) -> Result<DeliveryOutcome, Refusal> {
        let (pid, wid) = (input.pid as i32, aim.window);
        let key = resolve_cursor_key(&input.call);
        let (prompt, mode) = (input.call.prompt, input.call.delivery);
        let snapshot = WindowChangeDetector::snapshot(KEY_FOCUS.prior());
        let observe = observe(self.state.cursor_registry.clone(), key.clone());
        let (x, y) = aim.to.screen;
        let drag = input.action;
        OVERLAY.send(&key, OverlayCommand::SetPressed(true));
        let dragged = spawn_blocking(move || {
            let target = ForegroundTarget {
                pid,
                window: wid,
                hid: true,
                owner_verified: false,
            };
            with_foreground(
                || ForegroundHold::acquire(target),
                |hold| {
                    let modifiers: Vec<&str> = drag.modifiers.iter().map(String::as_str).collect();
                    let gesture = mouse::Drag {
                        from: aim.from,
                        to: aim.to,
                        duration_ms: drag.duration_ms,
                        steps: drag.steps,
                        modifiers: &modifiers,
                        button: aim.button,
                    };
                    hold.send(|| {
                        drag_foreground(prompt, gesture, observe)?;
                        // Hold the front until AppKit finishes the drop:
                        // restoring the previous app while the session is
                        // still open cancels it.
                        await_drag_session_end(pid);
                        Ok(())
                    })
                },
            )
        })
        .await;
        OVERLAY.send(&key, OverlayCommand::SetPressed(false));
        apps::invalidate_frontmost_pid_cache();
        let changes = snapshot.detect_async().await;
        apps::invalidate_frontmost_pid_cache();
        OVERLAY.send(&key, OverlayCommand::PinAbove(wid.into()));
        dragged.map_err(Refusal::task)?.map_err(failed)?;
        let sent = DeliveryOutcome::sent(ActionTransport::MacosCgEventHid, mode);
        Ok(changes.after(sent.at(x, y)))
    }
}

impl Native {
    /// The operator allowed a brief foreground step (trycua/cua#5478) and the
    /// background drag started a native drag-and-drop session, which macOS
    /// tracks with the real pointer. Repeat only this drag in the foreground,
    /// which fronts the window, drives the pointer, then hands the frontmost
    /// app and the pointer back. Check both and report the step in the result.
    async fn brief_foreground_drag(
        &self,
        mut input: Input<Self, Drag>,
        wid: u32,
        prior_front: Option<i32>,
    ) -> Result<DeliveryOutcome, Refusal> {
        let pid = input.pid;
        let read_pointer = || async { spawn_blocking(pointer_location).await.ok().flatten() };
        let pointer_before = read_pointer().await;
        tracing::info!(
            pid,
            window_id = wid,
            ?prior_front,
            "drag: background drop impossible (drag-and-drop session); \
             operator allowed a brief foreground step"
        );
        input.call.delivery = DeliveryMode::Foreground;
        let result = match Perform::<Drag>::aim(self, &input).await {
            Ok(aim) => {
                Perform::<Drag>::show(self, &input, &aim).await;
                Perform::<Drag>::in_front(self, input, aim).await
            }
            Err(refusal) => Err(refusal),
        };
        // The foreground drag leaves the pointer on the drop point (after the
        // drop has finished, see `await_drag_session_end`); this step promised
        // to hand it back, so put it where the user left it.
        if let Some((x, y)) = pointer_before {
            let _ = spawn_blocking(move || mouse::move_cursor_desktop(x, y)).await;
        }
        let pointer_after = read_pointer().await;
        let frontmost_restored =
            prior_front.is_none() || apps::frontmost_pid_fresh() == prior_front;
        let pointer_restored = pointer_before
            .zip(pointer_after)
            .map(|((bx, by), (ax, ay))| (bx - ax).hypot(by - ay) <= 1.0);
        tracing::info!(
            pid,
            window_id = wid,
            frontmost_restored,
            ?pointer_restored,
            failed = result.is_err(),
            "drag: brief foreground step finished"
        );
        let step = Caution::BriefForeground {
            frontmost_restored,
            pointer_restored,
        };
        match result {
            Ok(sent) => Ok(sent.note(Note::Caution(step))),
            Err(refusal) => Err(refusal.beside(step)),
        }
    }

    /// Background drag in an Electron window through its main process
    /// ([`crate::input::electron_drag`]). Refuses when the app's inspector
    /// is unavailable (for example the inspector fuse is off).
    ///
    /// Chromium reads a mouse event's held buttons from the hardware state,
    /// which a window-routed press does not change, so a page would see the
    /// moves with `buttons == 0`, release its pointer capture and lose the
    /// drop. Sent from the main process, the held button is part of the event.
    async fn electron_drag(
        &self,
        input: Input<Self, Drag>,
        aim: DragAim,
    ) -> Result<DeliveryOutcome, Refusal> {
        use crate::input::electron_drag::{
            electron_drag_js, parse_electron_drag_reply, ElectronDragReply, ElectronDragSpec,
        };
        let (pid, wid) = (input.pid as i32, aim.window);
        let cursor_key = &resolve_cursor_key(&input.call);
        let (from, to) = (aim.from, aim.to);
        let [from_local, to_local] =
            [from, to].map(|aim| aim.window.map_or(aim.screen, |(_, local)| local));
        let to_screen = to.screen;
        let spec = ElectronDragSpec {
            window_id: wid,
            from: from_local,
            to: to_local,
            steps: input.action.steps,
            duration_ms: input.action.duration_ms,
            button: aim.button,
            modifiers: input.action.modifiers,
        };
        let cursors = &self.state.cursor_registry;
        OVERLAY.send(cursor_key, OverlayCommand::SetPressed(true));
        let reply = crate::browser::execute_main(&electron_drag_js(&spec), pid).await;
        let outcome = match &reply {
            Ok(text) => parse_electron_drag_reply(text),
            Err(_) => None,
        };
        if matches!(outcome, Some(ElectronDragReply::Delivered { .. })) {
            cursors.aim(cursor_key, to_screen.0, to_screen.1);
        }
        OVERLAY.send(cursor_key, OverlayCommand::SetPressed(false));
        match outcome {
            Some(ElectronDragReply::Delivered {
                route, html5_drop, ..
            }) => {
                let dropped = if html5_drop {
                    "; an HTML5 drag and drop was dropped at the end point"
                } else {
                    ""
                };
                // Chromium trusted input via CDP Input or sendInputEvent.
                Ok(DeliveryOutcome::sent(
                    ActionTransport::BrowserCdpInputMouse,
                    ActualDelivery::Background,
                )
                .at(to_screen.0, to_screen.1)
                .detail(format!("through the app's main process ({route}){dropped}")))
            }
            other => {
                let reason = match (other, &reply) {
                    (Some(ElectronDragReply::Refused { reason }), _) => reason,
                    (_, Err(error)) => error.to_string(),
                    (_, Ok(text)) => format!("unexpected inspector reply: {text}"),
                };
                Err(NoBackground::ElectronDrag { reason }.into())
            }
        }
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

/// Post the gesture to the window and see whether it dropped where it ends.
///
/// A drag that starts a system drag-and-drop session (list reordering, file
/// drags, HTML5 draggable) shows its drag image in a window of the target at
/// the dragging level. AppKit ends a session started by window-routed events
/// soon after it starts, dropping at the last dragged point, so the gesture
/// holds the drop point until the image goes away. A session that outlives the
/// hold did not drop there.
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

/// Show each dispatched pointer position on the agent cursor.
fn observe(cursors: Arc<CursorRegistry>, cursor_key: String) -> impl FnMut(f64, f64) {
    move |x, y| cursors.follow(&cursor_key, x, y)
}

/// Wait (up to 2 s) until `pid` shows no drag image, so a drag-and-drop
/// session started by a foreground drag has finished dropping, then let its
/// main thread end the session. A drag that started no session returns almost at once.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::os::{native::State, testing::Published};
    use cua_driver_core::tool::Tool as _;
    use std::sync::Arc;

    #[tokio::test]
    async fn window_drag_without_window_id_is_refused_in_both_modes() {
        let tool = Arc::new(State::new(false, false, None))
            .tool(cua_driver_core::os_backend::Operation::Drag);
        for delivery_mode in [None, Some("background"), Some("foreground")] {
            let mut args = serde_json::json!({
                "pid": 4242,
                "from_x": 1, "from_y": 2, "to_x": 3, "to_y": 4,
            });
            if let Some(mode) = delivery_mode {
                args["delivery_mode"] = serde_json::json!(mode);
            }
            let result = tool.invoke(args).await;
            assert_eq!(result.is_error, Some(true));
            let structured = result.structured_content.unwrap();
            assert_eq!(structured["code"], "window_id_required");
            assert_eq!(structured["effect"], "refused");
        }
    }

    #[test]
    fn foreground_hid_drag_maps_dead_and_mismatched_windows_to_structured_refusals() {
        let pid = std::process::id() as libc::pid_t;
        let start = std::time::Instant::now();
        let err = ForegroundHold::acquire(ForegroundTarget {
            pid,
            window: 0,
            hid: true,
            owner_verified: false,
        })
        .err()
        .expect("nothing may be fronted for a closed window");
        assert!(
            start.elapsed() < std::time::Duration::from_millis(200),
            "dead window must fail fast without waiting for focus settle"
        );
        let failure = failed(err);
        let structured = failure.fields();
        assert_eq!(structured["code"], "window_not_found");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
        assert_eq!(structured["pid"], pid);
        assert_eq!(structured["window_id"], 0);

        let mismatch = failed(
            crate::input::skylight::check_window_owner_from(
                42,
                122,
                crate::windows::WindowOwner::ForeignPid {
                    owner_pid: 99,
                    owner_app_name: "Browser".into(),
                },
            )
            .unwrap_err()
            .into(),
        );
        let mismatch_structured = mismatch.fields();
        assert_eq!(mismatch_structured["code"], "window_pid_mismatch");
        assert_eq!(mismatch_structured["effect"], "refused");
        assert_eq!(mismatch_structured["dispatched"], false);
        assert_eq!(mismatch_structured["pid"], 42);
        assert_eq!(mismatch_structured["window_id"], 122);
        assert_eq!(mismatch_structured["owner_pid"], 99);
        assert_eq!(mismatch_structured["owner_app_name"], "Browser");

        let other = failed(anyhow::anyhow!("window never focused"));
        assert!(other.fields().is_null());
    }

    #[test]
    fn pre_drag_snapshot_reuses_single_capture_and_recaptures_after_clear() {
        let make_desc = |window_id, pid, layer, title: &str| crate::windows::WindowDescription {
            window_id,
            pid,
            app_name: "App".into(),
            title: title.into(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            layer,
            is_on_screen: true,
            alpha: 1.0,
        };
        let mut cache = crate::windows::OnScreenWindows::default();
        let mut captures = 0usize;
        let initial = cache.get_or_capture_with(|| {
            captures += 1;
            vec![make_desc(1, 10, 0, "Front"), make_desc(2, 42, 0, "Target")]
        });
        assert_eq!(initial.len(), 2);
        let shared = cache.clone();
        let reused = shared.as_deref().expect("snapshot shared via clone");
        assert!(!stacked(reused).raised(42, 10));
        assert_eq!(
            crate::windows::frontmost_visible_layer0_window_id(reused, 10),
            Some(1)
        );
        assert_eq!(captures, 1);

        // Clearing across a mutating/activating boundary drops the snapshot.
        cache.clear();
        assert!(cache.as_deref().is_none());
        let refreshed = cache.get_or_capture_with(|| {
            captures += 1;
            vec![make_desc(2, 42, 0, "Target"), make_desc(1, 10, 0, "Front")]
        });
        assert!(stacked(refreshed).raised(42, 10));
        assert_eq!(captures, 2);
    }
}

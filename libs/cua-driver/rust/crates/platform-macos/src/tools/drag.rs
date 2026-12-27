// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! drag tool — matches the Swift reference DragTool.swift.
//!
//! Press-drag-release gesture: mouseDown at (from_x, from_y), N interpolated
//! mouseDragged events along the path, mouseUp at (to_x, to_y).
//!
//! All coordinates are in window-local screenshot pixels (same space as
//! `get_window_state` returns).

use cua_driver_core::action_record::{ActionTransport, ActualDelivery};
use cua_driver_core::delivery::DeliveryMode;
use cua_driver_core::desktop_state::{desktop, spawn_blocking, DesktopMode};
use cua_driver_core::interactive_input::PointerButton;
use cua_driver_core::os_backend::{DeliveryOutcome, Refusal};
use cua_driver_core::protocol::Content;
use serde_json::Value;

use std::sync::Arc;

use super::action_common::{input_refusal, run_input, BackgroundPixelFocus, KnownTarget};
#[cfg(test)]
use super::ToolState;
use crate::apps;
use crate::input::mouse::{
    button_named, drag_background, drag_foreground_restoring_cursor, Aim, BackgroundDragOutcome,
    Drag,
};
use crate::key_focus_guard::{stacked, KEY_FOCUS};
use crate::window_change_detector::WindowChangeDetector;
use cursor_overlay::{CursorRegistry, OverlayCommand, OVERLAY};

impl super::backend::Native {
    pub(super) async fn deliver_drag(
        &self,
        drag: cua_driver_core::os_backend::Drag,
    ) -> Result<DeliveryOutcome, Refusal> {
        let mut in_front = drag.clone();
        in_front.call.delivery = DeliveryMode::Foreground;
        let cua_driver_core::os_backend::Drag {
            call,
            pid,
            window_id,
            points,
            button: button_str,
            modifiers,
            duration_ms,
            steps,
        } = drag;
        let [(from_x, from_y), (to_x, to_y)] = points;
        let cursor_key = super::cursor_tools::resolve_cursor_key(&call);
        let Some(button) = button_named(&button_str) else {
            return Err(Refusal::failed(format!(
                "Unknown button \"{button_str}\" — expected left, right, or middle."
            )));
        };
        let prompt = call.prompt;
        let Some(pid) = pid else {
            let (from_x, from_y) = super::desktop_screenshot_point(from_x, from_y);
            let (to_x, to_y) = super::desktop_screenshot_point(to_x, to_y);
            super::desktop_pointer_guard::check(
                "drag",
                &call,
                vec![(from_x, from_y), (to_x, to_y)],
            )
            .await?;
            let observe = observe(self.state.cursor_registry.clone(), cursor_key.clone());
            OVERLAY.send(&cursor_key, OverlayCommand::SetPressed(true));

            let dragged = run_input("desktop drag", move || {
                let modifiers: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                let drag = Drag {
                    from: Aim::desktop(from_x, from_y),
                    to: Aim::desktop(to_x, to_y),
                    duration_ms,
                    steps,
                    modifiers: &modifiers,
                    button,
                };
                drag_foreground_restoring_cursor(prompt, 0, drag, observe, |restoring| {
                    // An open drag-and-drop session follows the pointer.
                    let windows = restoring.then(crate::windows::on_screen_descriptions_shared);
                    if let Some(pid) = windows.and_then(|windows| drag_image_owner(&windows)) {
                        await_drag_session_end(pid);
                    }
                })
            })
            .await;
            apps::invalidate_frontmost_pid_cache();
            OVERLAY.send(&cursor_key, OverlayCommand::SetPressed(false));
            dragged?;
            return Ok(DeliveryOutcome::untargeted(
                ActionTransport::MacosCgEventHid,
                format!(
                    "Dragged desktop from ({from_x:.1}, {from_y:.1}) to ({to_x:.1}, {to_y:.1})."
                ),
            ));
        };
        let pid = pid as i32;
        let delivery_mode = call.delivery;
        let fg = delivery_mode.is_foreground();
        let Some(wid) = window_id.and_then(|w| u32::try_from(w).ok()) else {
            return Err(window_id_required(fg));
        };
        let window_id = Some(wid);
        let ratio = super::screenshot_scale(&self.state, &call, pid, window_id)?;
        let [(from_x, from_y), (to_x, to_y)] =
            cua_driver_core::os_backend::scale_points(points, ratio);
        let frame = super::px_frame::resolve_or_refuse(pid, wid).await?;
        let [from, to] = [(from_x, from_y), (to_x, to_y)].map(|(x, y)| {
            let (screen, local) = frame.to_screen(x, y);
            Aim::in_window(wid, screen, local)
        });
        let ((from_sx, from_sy), (to_sx, to_sy)) = (from.screen, to.screen);

        // A toolkit that reads the hardware pointer (Tk) or drops routed
        // mouse events (LibreOffice VCL) cannot take a background gesture;
        // refuse before any activation or dispatch.
        let mut pre_drag_windows = crate::windows::OnScreenWindows::default();
        if !fg {
            super::pixel_route::resolve(
                pid,
                false,
                window_id,
                "mouse_drag",
                super::pixel_route::PointerGesture::Other,
            )
            .await?;
            pre_drag_windows = super::refuse_point_under_own_popup_with_windows(
                pid,
                wid,
                from_sx,
                from_sy,
                pre_drag_windows,
            )
            .await?;
            // Chromium reads a mouse event's held buttons from the hardware
            // state, which a window-routed press does not change, so an
            // Electron page sees the drag moves with buttons == 0, releases
            // its pointer capture and loses the drop. Send the gesture from
            // the app's main process instead, where the held button is part
            // of the event; refuse when that route is unavailable.
            if crate::browser::is_electron(pid) {
                return self
                    .electron_background_drag(
                        &cursor_key,
                        pid,
                        wid,
                        [from, to],
                        duration_ms,
                        steps,
                        &modifiers,
                        button,
                    )
                    .await;
            }
        }

        // Animate agent cursor along drag path (start → end).
        OVERLAY.send(&cursor_key, OverlayCommand::PinAbove(wid as u64));
        self.state
            .cursor_registry
            .aim(&cursor_key, from_sx, from_sy);

        // ── Focus-suppression wrap (Swift WindowChangeDetector + FocusGuard) ──
        // Drags can trigger drag-and-drop side-effects that spawn helper
        // windows (drop on Dock, drop on background app icon). In the
        // background the target itself may become AppKit-active without
        // raising; anything else that takes focus is reported and undone.
        let prior_front = KEY_FOCUS.prior();
        let undo = cua_driver_core::desktop_state::UndoWatch::arm();
        let snapshot = if fg {
            WindowChangeDetector::snapshot(prior_front)
        } else {
            WindowChangeDetector::snapshot_allowing_activation_with_windows(
                prior_front,
                pid,
                &mut pre_drag_windows,
            )
        };

        // Background prologue, as for a background pixel click: keep the
        // user's key focus if the gesture opens a menu, remember their key
        // window, and make the target window AppKit-key without raising it.
        let _key_focus = if fg {
            None
        } else {
            let stack = pre_drag_windows.as_deref().map(stacked);
            spawn_blocking(move || KEY_FOCUS.protect(pid, stack.as_ref()))
                .await
                .ok()
                .flatten()
        };
        // Move/drop `pre_drag_windows` here so the snapshot cannot be reused
        // after `BackgroundPixelFocus::enter` activates or sleeps.
        let focus = if fg {
            drop(pre_drag_windows);
            None
        } else {
            match BackgroundPixelFocus::enter(
                undo,
                (pid, wid),
                prior_front,
                KnownTarget::default(),
                &cursor_key,
                pre_drag_windows,
            )
            .await
            {
                Ok(focus) => Some(focus),
                Err(refusal) => return Err(refusal),
            }
        };

        // Dispatch blocking drag synthesis.
        let mods_owned = modifiers.clone();
        let observe = observe(self.state.cursor_registry.clone(), cursor_key.clone());
        OVERLAY.send(&cursor_key, OverlayCommand::SetPressed(true));
        let result = KEY_FOCUS
            .suppressed(
                // Neither mode suppresses the target: foreground deliberately
                // activates it for the HID gesture, and background lets the
                // no-raise prologue make it active; the restore below hands focus
                // back. Other apps that take focus are still suppressed.
                None,
                prior_front,
                "drag.CGEvent",
                None,
                || async move {
                    spawn_blocking(move || -> anyhow::Result<BackgroundDrag> {
                        let modifiers: Vec<&str> = mods_owned.iter().map(String::as_str).collect();
                        let drag = Drag {
                            from,
                            to,
                            duration_ms,
                            steps,
                            modifiers: &modifiers,
                            button,
                        };
                        if fg {
                            // Keep the exact target window active for the
                            // complete HID gesture, then restore the prior
                            // front process.
                            return crate::input::skylight::with_foreground_hid_activation(
                                pid as libc::pid_t,
                                wid,
                                || {
                                    // Hold the front until AppKit finishes the
                                    // drop: restoring the previous app while the
                                    // session is still open cancels it.
                                    drag_foreground_restoring_cursor(
                                        prompt,
                                        pid,
                                        drag,
                                        observe,
                                        |_| await_drag_session_end(pid),
                                    )
                                },
                            )
                            .map(|()| BackgroundDrag::Gesture);
                        }
                        // A drag that starts a system drag-and-drop session
                        // (list reordering, file drags, HTML5 draggable) shows
                        // its drag image in a window of the target at the
                        // dragging level. AppKit ends a session started by
                        // window-routed events soon after it starts, dropping
                        // at the last dragged point, so the gesture holds the
                        // drop point until the image goes away. A session that
                        // outlives the hold did not drop there.
                        let before = drag_image_windows(pid);
                        let session_open = || !drag_image_windows(pid).is_subset(&before);
                        let outcome = drag_background(pid, drag, observe, session_open)?;
                        Ok(match outcome {
                            BackgroundDragOutcome::DragSession { ended: false } => {
                                BackgroundDrag::SessionOpen
                            }
                            BackgroundDragOutcome::DragSession { ended: true } => {
                                BackgroundDrag::SessionDropped
                            }
                            // A session that showed only after the release is
                            // sliding its image back: nothing dropped.
                            BackgroundDragOutcome::Completed if session_open() => {
                                BackgroundDrag::SessionOpen
                            }
                            BackgroundDragOutcome::Completed => BackgroundDrag::Gesture,
                        })
                    })
                    .await
                },
            )
            .await;
        OVERLAY.send(&cursor_key, OverlayCommand::SetPressed(false));

        apps::invalidate_frontmost_pid_cache();
        if let Some(focus) = focus {
            focus.restore().await;
        }

        let changes = snapshot.detect_async().await;
        apps::invalidate_frontmost_pid_cache();

        OVERLAY.send(&cursor_key, OverlayCommand::PinAbove(wid as u64));

        let mod_suffix = if modifiers.is_empty() {
            String::new()
        } else {
            format!(" with {}", modifiers.join("+"))
        };
        let btn_suffix = if button_str == "left" {
            String::new()
        } else {
            format!(" ({button_str} button)")
        };
        let (route_note, transport) = if fg {
            (
                "delivery_mode:foreground; window fronted, hardware pointer moved, HID event tap",
                ActionTransport::MacosCgEventHid,
            )
        } else {
            (
                "background: routed to the window's pid, pointer not moved, window not raised",
                ActionTransport::MacosCgEventPid,
            )
        };
        let session_note = if matches!(&result, Ok(Ok(BackgroundDrag::SessionDropped))) {
            " The gesture started a macOS drag-and-drop session; the driver held the drop \
             point until the session ended there."
        } else {
            ""
        };
        match result {
            Ok(Ok(BackgroundDrag::SessionOpen))
                if cua_driver_core::delivery::brief_foreground_allowed()
                    && delivery_mode.allows_escalation() =>
            {
                self.brief_foreground_drag(in_front, pid, wid, prior_front)
                    .await
            }
            Ok(Ok(BackgroundDrag::SessionOpen)) => {
                Err(drag_session_refusal(pid, wid, changes.result_suffix()))
            }
            Ok(Ok(_)) => Ok(changes.after(DeliveryOutcome::sent(
                transport,
                delivery_mode,
                format!(
                    "✅ Posted drag{btn_suffix}{mod_suffix} to pid {pid} window {wid} \
                 from window-pixel ({}, {}) → ({}, {}), \
                 screen ({}, {}) → ({}, {}) \
                 in {duration_ms}ms / {steps} steps ({route_note}; not driver-verified — \
                 confirm via screenshot).{session_note}",
                    from_x as i64,
                    from_y as i64,
                    to_x as i64,
                    to_y as i64,
                    from_sx as i64,
                    from_sy as i64,
                    to_sx as i64,
                    to_sy as i64,
                ),
            ))),
            Ok(Err(e)) => Err(delivery_failed(e)),
            Err(e) => Err(Refusal::task(e)),
        }
    }
}

impl super::backend::Native {
    /// The operator allowed a brief foreground step (trycua/cua#5478) and the
    /// background drag started a native drag-and-drop session, which macOS
    /// tracks with the real pointer. Repeat only this drag in the foreground,
    /// which fronts the window, drives the pointer, then hands the frontmost
    /// app and the pointer back. Check both and report the step in the result.
    async fn brief_foreground_drag(
        &self,
        drag: cua_driver_core::os_backend::Drag,
        pid: i32,
        wid: u32,
        prior_front: Option<i32>,
    ) -> Result<DeliveryOutcome, Refusal> {
        let pointer_before = spawn_blocking(super::cursor_tools::settled_pointer_location)
            .await
            .ok()
            .flatten();
        tracing::info!(
            pid,
            window_id = wid,
            ?prior_front,
            "drag: background drop impossible (drag-and-drop session); \
             operator allowed a brief foreground step"
        );
        let result = cua_driver_core::os_backend::OsBackend::drag(self, drag).await;

        // On an isolated desktop the foreground drag hands the pointer back
        // itself. In `--foreground` host mode it leaves the pointer on the drop
        // point, but this step promised to hand it back.
        if let Some((x, y)) = pointer_before.filter(|_| DesktopMode::foreground()) {
            let _ = spawn_blocking(move || crate::input::mouse::move_cursor_desktop(x, y)).await;
        }
        let pointer_after = spawn_blocking(super::cursor_tools::pointer_location)
            .await
            .ok()
            .flatten();
        let front_after = apps::frontmost_pid_fresh();
        let restored_frontmost = prior_front.is_none() || front_after == prior_front;
        let restored_pointer = match (pointer_before, pointer_after) {
            (Some((bx, by)), Some((ax, ay))) => Some((bx - ax).hypot(by - ay) <= 1.0),
            _ => None,
        };
        tracing::info!(
            pid,
            window_id = wid,
            restored_frontmost,
            ?restored_pointer,
            failed = result.is_err(),
            "drag: brief foreground step finished"
        );

        let step = brief_foreground_step(restored_frontmost, restored_pointer);
        let note = brief_foreground_note(restored_frontmost, restored_pointer);
        match result {
            Ok(mut sent) => {
                let summary = std::mem::replace(&mut sent.summary, note);
                sent.more.insert(0, Content::text(summary));
                Ok(sent)
            }
            Err(refusal) => Err(Refusal::reported(note, refusal.fields().clone())
                .with("foreground_step", step)
                .note(refusal.to_string())),
        }
    }

    /// Background drag in an Electron window through its main process
    /// ([`crate::input::electron_drag`]). Refuses when the app's inspector
    /// is unavailable (for example the inspector fuse is off).
    #[allow(clippy::too_many_arguments)]
    async fn electron_background_drag(
        &self,
        cursor_key: &str,
        pid: i32,
        wid: u32,
        [from, to]: [Aim; 2],
        duration_ms: u64,
        steps: usize,
        modifiers: &[String],
        button: PointerButton,
    ) -> Result<DeliveryOutcome, Refusal> {
        use crate::input::electron_drag::{
            electron_drag_js, parse_electron_drag_reply, ElectronDragReply, ElectronDragSpec,
        };
        let [from_local, to_local] =
            [from, to].map(|aim| aim.window.map_or(aim.screen, |(_, local)| local));
        let (from_screen, to_screen) = (from.screen, to.screen);
        let spec = ElectronDragSpec {
            window_id: wid,
            from: from_local,
            to: to_local,
            steps,
            duration_ms,
            button,
            modifiers: modifiers.to_vec(),
        };
        let cursors = &self.state.cursor_registry;
        OVERLAY.send(cursor_key, OverlayCommand::PinAbove(wid as u64));
        cursors.aim(cursor_key, from_screen.0, from_screen.1);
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
                let dnd = if html5_drop {
                    " The gesture started an HTML5 drag and drop; the driver kept it out of the \
                     native drag session and dropped it at the end point."
                } else {
                    ""
                };
                Ok(DeliveryOutcome::sent(
                    // Chromium trusted input via CDP Input or sendInputEvent.
                    ActionTransport::BrowserCdpInputMouse,
                    ActualDelivery::Background,
                    format!(
                        "✅ Posted drag to Electron pid {pid} window {wid} from window-point \
                     ({:.0}, {:.0}) → ({:.0}, {:.0}) through the app's main process \
                     ({route}); pointer not moved, window not raised, focus kept.{dnd} \
                     Not driver-verified — confirm via screenshot.",
                        from_local.0, from_local.1, to_local.0, to_local.1,
                    ),
                ))
            }
            other => {
                let reason = match (other, &reply) {
                    (Some(ElectronDragReply::Refused { reason }), _) => reason,
                    (_, Err(error)) => error.to_string(),
                    (_, Ok(text)) => format!("unexpected inspector reply: {text}"),
                };
                Err(Refusal::background(
                    "background_unavailable",
                    format!("{ELECTRON_BACKGROUND_DRAG_UNAVAILABLE} ({reason})"),
                    "the Electron app's main process could not take the drag",
                    serde_json::json!({
                        "effect": "refused",
                        "event_kind": "mouse_drag",
                        "reason": "electron_main_process_unavailable",
                        "requires": ["delivery_mode:foreground", "window_id"],
                    }),
                ))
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

/// Show each dispatched pointer position on the agent cursor.
fn observe(cursors: Arc<CursorRegistry>, cursor_key: String) -> impl FnMut(f64, f64) {
    move |x, y| cursors.follow(&cursor_key, x, y)
}

/// The app showing a drag image, for a drag not addressed to one.
fn drag_image_owner(windows: &[crate::windows::WindowDescription]) -> Option<i32> {
    windows
        .iter()
        .find(|window| window.layer == DRAGGING_WINDOW_LEVEL)
        .map(|window| window.pid)
}

/// Wait (up to 2 s) until `pid` shows no drag image, so a drag-and-drop
/// session started by a foreground drag has finished dropping, then let its
/// main thread end the session. A drag that started no session returns almost at once.
fn await_drag_session_end(pid: i32) {
    // The HID release has already had its own 100 ms to drain.
    // Only a visible drag image needs the additional drop settle.
    if !await_drag_image_gone(|| !drag_image_windows(pid).is_empty()) {
        return;
    }
    // AppKit takes the image away as the drop ends, on the thread that then
    // ends the session.
    crate::ax::bindings::main_thread_turn(pid, std::time::Duration::from_millis(150));
}

/// Wait (up to 2 s) while a drag image is `showing`. Returns whether one was.
fn await_drag_image_gone(mut showing: impl FnMut() -> bool) -> bool {
    if !showing() {
        return false;
    }
    let ms = std::time::Duration::from_millis;
    desktop().poll(std::time::Instant::now() + ms(2000), ms(25), || {
        (!showing()).then_some(())
    });
    true
}

/// Structured record of a brief foreground step, for the agent and the log.
fn brief_foreground_step(restored_frontmost: bool, restored_pointer: Option<bool>) -> Value {
    serde_json::json!({
        "used": true,
        "reason": "drag_and_drop_session",
        "allowed_by": cua_driver_core::delivery::BRIEF_FOREGROUND_ENV,
        "background_attempt": "no_drop",
        "restored_frontmost": restored_frontmost,
        "restored_pointer": restored_pointer,
    })
}

fn brief_foreground_note(restored_frontmost: bool, restored_pointer: Option<bool>) -> String {
    let mut note = String::from(
        "Brief foreground step: the background drag started a macOS drag-and-drop session, \
         which follows the real pointer, so the driver repeated this one drag in the \
         foreground because the operator allowed it. The window came forward and the \
         pointer moved for the drag only.",
    );
    note.push_str(if restored_frontmost {
        " The previous frontmost app is back in front."
    } else {
        " The previous frontmost app did NOT come back to the front; tell the user."
    });
    note.push_str(match restored_pointer {
        Some(true) => " The pointer is back where it was.",
        Some(false) => " The pointer did NOT return to where it was; tell the user.",
        None => " The pointer position could not be checked.",
    });
    note
}

/// `kCGDraggingWindowLevel`: AppKit shows the image of a live (or sliding
/// back) drag-and-drop session in a window of the source app at this level.
const DRAGGING_WINDOW_LEVEL: i32 = 500;

const ELECTRON_BACKGROUND_DRAG_UNAVAILABLE: &str = "Background drag is unavailable for this \
     Electron window on macOS: a window-routed drag cannot hold the page's mouse button \
     (Chromium reads it from the hardware), and the app's main process did not take the drag. \
     Use the app's own controls (a button, menu item or keyboard route) or, if the user allows \
     the window to come forward, retry with delivery_mode:\"foreground\".";

fn drag_image_windows(pid: i32) -> std::collections::HashSet<u32> {
    crate::windows::pid_on_screen_windows_any_layer(pid)
        .into_iter()
        .filter(|window| window.layer == DRAGGING_WINDOW_LEVEL)
        .map(|window| window.window_id)
        .collect()
}

fn drag_session_refusal(pid: i32, wid: u32, suffix: String) -> Refusal {
    Refusal::background(
        "background_unavailable",
        format!(
            "The background drag in pid {pid} window {wid} started a macOS drag-and-drop \
             session (for example reordering a list, moving a file or dragging page content), \
             and the session did not end at the drop point while the driver held it there, so \
             the drop did not land at the requested point. Look for a route that is not a drag \
             (a Move Up/Down button or menu item, a context-menu command, a keyboard shortcut, \
             cut and paste). If the drag is the only route and the user allows the window to \
             come forward, retry with delivery_mode:\"foreground\".{suffix}"
        ),
        "drag-and-drop sessions follow the hardware pointer on macOS",
        serde_json::json!({
            "effect": "no_drop",
            "event_kind": "mouse_drag",
            "reason": "drag_and_drop_session",
            "requires": ["delivery_mode:foreground", "window_id"],
        }),
    )
}

fn delivery_failed(error: anyhow::Error) -> Refusal {
    input_refusal(&error).unwrap_or_else(|| Refusal::failed(format!("drag failed: {error}")))
}

fn window_id_required(foreground: bool) -> Refusal {
    let mode = if foreground {
        "foreground"
    } else {
        "background"
    };
    Refusal::other(
        "window_id_required",
        format!(
            "A {mode} drag on macOS needs window_id: the gesture is addressed to one exact \
         window. Read it from list_windows or get_window_state and retry."
        ),
        serde_json::json!({"effect": "refused"}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_desktop_drag_finds_the_app_showing_a_drag_image() {
        let window = |pid, layer| crate::windows::WindowDescription {
            window_id: pid as u32,
            pid,
            app_name: String::new(),
            title: String::new(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 10.0,
                height: 10.0,
            },
            layer,
            is_on_screen: true,
            alpha: 1.0,
        };
        let normal = [window(1, 0), window(2, 101)];
        assert_eq!(drag_image_owner(&normal), None);
        let dragging = [window(1, 0), window(3, DRAGGING_WINDOW_LEVEL)];
        assert_eq!(drag_image_owner(&dragging), Some(3));
    }

    #[test]
    fn a_drag_session_is_awaited_until_its_image_goes_away() {
        let mut reads = [true, true, true, false].into_iter();
        assert!(await_drag_image_gone(|| reads.next().unwrap()));
        assert_eq!(reads.next(), None, "returned while the image was showing");

        let mut reads = 0;
        assert!(!await_drag_image_gone(|| {
            reads += 1;
            false
        }));
        assert_eq!(reads, 1);
    }
    use cua_driver_core::tool::Tool as _;

    #[tokio::test]
    async fn window_drag_without_window_id_is_refused_in_both_modes() {
        let tool = Arc::new(ToolState::new(false, false, None))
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
    fn brief_foreground_step_reports_what_was_restored() {
        let step = super::brief_foreground_step(true, Some(true));
        assert_eq!(step["used"], true);
        assert_eq!(step["reason"], "drag_and_drop_session");
        assert_eq!(step["allowed_by"], "CUA_DRIVER_ALLOW_BRIEF_FOREGROUND");
        assert_eq!(step["restored_frontmost"], true);
        assert_eq!(step["restored_pointer"], true);
        let unknown = super::brief_foreground_step(false, None);
        assert_eq!(unknown["restored_frontmost"], false);
        assert!(unknown["restored_pointer"].is_null());

        let note = super::brief_foreground_note(true, Some(true));
        assert!(note.contains("Brief foreground step"));
        assert!(note.contains("frontmost app is back"));
        assert!(note.contains("pointer is back"));
        let failed = super::brief_foreground_note(false, Some(false));
        assert!(failed.contains("did NOT come back"));
        assert!(failed.contains("did NOT return"));
    }

    #[test]
    fn foreground_hid_drag_maps_dead_and_mismatched_windows_to_structured_refusals() {
        let pid = std::process::id() as libc::pid_t;
        let start = std::time::Instant::now();
        let err = crate::input::skylight::with_foreground_hid_activation(pid, 0, || {
            panic!("must not dispatch a drag to a closed window")
        })
        .unwrap_err();
        assert!(
            start.elapsed() < std::time::Duration::from_millis(200),
            "dead window must fail fast without waiting for focus settle"
        );
        let failure = delivery_failed(err);
        let structured = failure.fields();
        assert_eq!(structured["code"], "window_not_found");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["dispatched"], false);
        assert_eq!(structured["pid"], pid);
        assert_eq!(structured["window_id"], 0);
        assert_eq!(
            structured["message"],
            "window_id 0 is closed, stale, or unknown"
        );

        let mismatch = delivery_failed(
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

        let other = delivery_failed(anyhow::anyhow!("window never focused"));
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

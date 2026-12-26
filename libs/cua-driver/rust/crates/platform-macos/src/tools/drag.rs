// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! drag tool — matches the Swift reference DragTool.swift.
//!
//! Press-drag-release gesture: mouseDown at (from_x, from_y), N interpolated
//! mouseDragged events along the path, mouseUp at (to_x, to_y).
//!
//! All coordinates are in window-local screenshot pixels (same space as
//! `get_window_state` returns).

use cua_driver_core::desktop_state::spawn_blocking;
use cua_driver_core::interactive_input::PointerButton;
use cua_driver_core::protocol::ToolResult;
use serde_json::Value;

#[cfg(test)]
use std::sync::Arc;

use super::action_common::{input_refusal, run_input, BackgroundPixelFocus, KnownTarget};
#[cfg(test)]
use super::ToolState;
use crate::apps;
use crate::input::mouse::{
    button_named, drag_background, drag_foreground, Aim, BackgroundDragOutcome, Drag,
};
use crate::key_focus_guard::{stacked, KEY_FOCUS};
use crate::window_change_detector::WindowChangeDetector;
use cua_driver_core::pacing::poll_until;

impl super::backend::Native {
    pub(super) async fn deliver_drag(&self, drag: cua_driver_core::os_backend::Drag) -> ToolResult {
        let mut in_front = drag.clone();
        in_front.call.delivery = cua_driver_core::delivery::DeliveryMode::Foreground;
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
            return ToolResult::error(format!(
                "Unknown button \"{button_str}\" — expected left, right, or middle."
            ));
        };
        let prompt = call.prompt;
        let Some(pid) = pid else {
            let (from_x, from_y) = super::desktop_screenshot_point(from_x, from_y);
            let (to_x, to_y) = super::desktop_screenshot_point(to_x, to_y);
            if let Some(refusal) = super::desktop_pointer_guard::check(
                "drag",
                &call,
                vec![(from_x, from_y), (to_x, to_y)],
            )
            .await
            {
                return refusal;
            }
            let cursor_for_drag = cursor_key.clone();
            crate::cursor::overlay::send_command(
                cursor_key.clone(),
                cursor_overlay::OverlayCommand::SetPressed(true),
            );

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
                drag_foreground(prompt, 0, drag, observe(cursor_for_drag))
            })
            .await;
            apps::invalidate_frontmost_pid_cache();
            crate::cursor::overlay::send_command(
                cursor_key.clone(),
                cursor_overlay::OverlayCommand::SetPressed(false),
            );
            if let Err(failure) = dragged {
                return failure;
            }
            self.state
                .cursor_registry
                .update_position(&cursor_key, to_x, to_y);
            return ToolResult::text(format!(
                "Dragged desktop from ({from_x:.1}, {from_y:.1}) to ({to_x:.1}, {to_y:.1})."
            ))
            .with_structured(serde_json::json!({
                "scope": "desktop",
                "path": "hid",
                "effect": "unverifiable"
            }));
        };
        let pid = pid as i32;
        let delivery_mode = call.delivery;
        let fg = delivery_mode.is_foreground();
        let Some(wid) = window_id.and_then(|w| u32::try_from(w).ok()) else {
            return window_id_required(fg);
        };
        let window_id = Some(wid);
        let ratio = match super::screenshot_scale(&self.state, &call, pid, window_id) {
            Ok(scale) => scale,
            Err(refusal) => return refusal,
        };
        let [(from_x, from_y), (to_x, to_y)] =
            cua_driver_core::os_backend::scale_points(points, ratio);
        let frame = match super::px_frame::resolve_or_refuse(pid, wid).await {
            Ok(frame) => frame,
            Err(refusal) => return refusal,
        };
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
            if let Err(refusal) = super::pixel_route::resolve(
                pid,
                false,
                window_id,
                "mouse_drag",
                super::pixel_route::PointerGesture::Other,
            )
            .await
            {
                return refusal;
            }
            pre_drag_windows = match super::refuse_point_under_own_popup_with_windows(
                pid,
                wid,
                from_sx,
                from_sy,
                pre_drag_windows,
            )
            .await
            {
                Ok(windows) => windows,
                Err(refusal) => return refusal,
            };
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
        // `animate_cursor_to` queues the glide on the overlay thread without
        // blocking or altering app window stacking.
        crate::cursor::overlay::send_command(
            cursor_key.clone(),
            cursor_overlay::OverlayCommand::PinAbove(wid as u64),
        );
        crate::cursor::overlay::animate_cursor_to(cursor_key.clone(), from_sx, from_sy, None);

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
                Err(refusal) => return refusal,
            }
        };
        let focus_without_raise = focus.as_ref().is_some_and(|focus| focus.without_raise);

        // Dispatch blocking drag synthesis.
        let mods_owned = modifiers.clone();
        let cursor_for_drag = cursor_key.clone();
        crate::cursor::overlay::send_command(
            cursor_key.clone(),
            cursor_overlay::OverlayCommand::SetPressed(true),
        );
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
                    spawn_blocking(move || -> anyhow::Result<SentDrag> {
                        let modifiers: Vec<&str> = mods_owned.iter().map(String::as_str).collect();
                        let drag = Drag {
                            from,
                            to,
                            duration_ms,
                            steps,
                            modifiers: &modifiers,
                            button,
                        };
                        let observe = observe(cursor_for_drag);
                        if fg {
                            // Keep the exact target window active for the
                            // complete HID gesture, then restore the prior
                            // front process.
                            return crate::input::skylight::with_foreground_hid_activation(
                                pid as libc::pid_t,
                                wid,
                                || {
                                    drag_foreground(prompt, pid, drag, observe)?;
                                    // Hold the front until AppKit finishes the
                                    // drop: restoring the previous app while the
                                    // session is still open cancels it.
                                    await_drag_session_end(pid);
                                    Ok(())
                                },
                            )
                            .map(|()| (BackgroundDrag::Gesture, None));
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
                        let outcome = drag_background(
                            pid,
                            drag,
                            observe,
                            session_open,
                            crate::hid_activity::user_button_held,
                        )?;
                        Ok(match outcome {
                            BackgroundDragOutcome::DragSession { ended: false } => {
                                (BackgroundDrag::SessionOpen, None)
                            }
                            BackgroundDragOutcome::DragSession { ended: true } => {
                                (BackgroundDrag::SessionDropped, None)
                            }
                            BackgroundDragOutcome::Completed { released: at } => {
                                (BackgroundDrag::Gesture, Some(Released { at, before }))
                            }
                        })
                    })
                    .await
                },
            )
            .await;
        crate::cursor::overlay::send_command(
            cursor_key.clone(),
            cursor_overlay::OverlayCommand::SetPressed(false),
        );
        apps::invalidate_frontmost_pid_cache();
        // Watch for a late session while the focus is handed back, which can
        // take longer than the session shows.
        let (mut result, released) = match result {
            Ok(Ok((outcome, released))) => (Ok(Ok(outcome)), released),
            Ok(Err(error)) => (Ok(Err(error)), None),
            Err(error) => (Err(error), None),
        };
        let late = released.map(|released| spawn_blocking(move || released.session_showed(pid)));
        if let Some(focus) = focus {
            focus.restore().await;
        }
        if let Some(late) = late {
            match late.await {
                Ok(true) => result = Ok(Ok(BackgroundDrag::SessionOpen)),
                Ok(false) => {}
                Err(error) => result = Err(error),
            }
        }
        if matches!(
            &result,
            Ok(Ok(BackgroundDrag::Gesture | BackgroundDrag::SessionDropped))
        ) {
            self.state
                .cursor_registry
                .update_position(&cursor_key, to_sx, to_sy);
        }

        let changes = snapshot.detect_async().await;
        apps::invalidate_frontmost_pid_cache();

        crate::cursor::overlay::send_command(
            cursor_key.clone(),
            cursor_overlay::OverlayCommand::PinAbove(wid as u64),
        );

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
        let (route_note, path) = if fg {
            (
                "delivery_mode:foreground; window fronted, hardware pointer moved, HID event tap",
                "cgevent_hid",
            )
        } else {
            (
                "background: routed to the window's pid, pointer not moved, window not raised",
                "cgevent",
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
                drag_and_drop_session_result(pid, wid, changes.result_suffix())
            }
            Ok(Ok(outcome)) => changes.result(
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
                serde_json::json!({
                    "path": path,
                    "delivery_mode": if fg { "foreground" } else { "background" },
                    "verified": false,
                    "effect": "unverifiable",
                    "drag_session": outcome == BackgroundDrag::SessionDropped,
                    "focus_without_raise": focus_without_raise
                }),
            ),
            Ok(Err(e)) => delivery_failed(e),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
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
    ) -> ToolResult {
        let pointer_before = spawn_blocking(super::cursor_tools::pointer_location)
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
        let mut result = cua_driver_core::os_backend::OsBackend::drag(self, drag).await;

        // The foreground drag leaves the pointer on the drop point (after the
        // drop has finished, see `await_drag_session_end`); this step promised
        // to hand it back, so put it where the user left it.
        if let Some((x, y)) = pointer_before {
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
            failed = result.is_error == Some(true),
            "drag: brief foreground step finished"
        );

        let step = brief_foreground_step(restored_frontmost, restored_pointer);
        let note = brief_foreground_note(restored_frontmost, restored_pointer);
        let mut structured = result
            .structured_content
            .take()
            .unwrap_or_else(|| serde_json::json!({}));
        if let Some(fields) = structured.as_object_mut() {
            fields.insert("foreground_step".to_owned(), step);
        }
        result.structured_content = Some(structured);
        result
            .content
            .insert(0, cua_driver_core::protocol::Content::text(note));
        result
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
    ) -> ToolResult {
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
        let cursor_key = cursor_key.to_owned();
        crate::cursor::overlay::send_command(
            cursor_key.clone(),
            cursor_overlay::OverlayCommand::PinAbove(wid as u64),
        );
        crate::cursor::overlay::animate_cursor_to(
            cursor_key.clone(),
            from_screen.0,
            from_screen.1,
            None,
        );
        crate::cursor::overlay::send_command(
            cursor_key.clone(),
            cursor_overlay::OverlayCommand::SetPressed(true),
        );
        let reply = crate::browser::execute_main(&electron_drag_js(&spec), pid).await;
        let outcome = match &reply {
            Ok(text) => parse_electron_drag_reply(text),
            Err(_) => None,
        };
        if matches!(outcome, Some(ElectronDragReply::Delivered { .. })) {
            crate::cursor::overlay::animate_cursor_to(
                cursor_key.clone(),
                to_screen.0,
                to_screen.1,
                None,
            );
            self.state
                .cursor_registry
                .update_position(&cursor_key, to_screen.0, to_screen.1);
        }
        crate::cursor::overlay::send_command(
            cursor_key.clone(),
            cursor_overlay::OverlayCommand::SetPressed(false),
        );
        match outcome {
            Some(ElectronDragReply::Delivered {
                route,
                drag_intercepted,
                html5_drop,
            }) => {
                let dnd = if html5_drop {
                    " The gesture started an HTML5 drag and drop; the driver kept it out of the \
                     native drag session and dropped it at the end point."
                } else {
                    ""
                };
                ToolResult::text(format!(
                    "✅ Posted drag to Electron pid {pid} window {wid} from window-point \
                     ({:.0}, {:.0}) → ({:.0}, {:.0}) through the app's main process \
                     ({route}); pointer not moved, window not raised, focus kept.{dnd} \
                     Not driver-verified — confirm via screenshot.",
                    from_local.0, from_local.1, to_local.0, to_local.1,
                ))
                .with_structured(serde_json::json!({
                    // Chromium trusted input via CDP Input or sendInputEvent.
                    "path": "trusted",
                    "electron_route": route,
                    "drag_intercepted": drag_intercepted,
                    "html5_drop": html5_drop,
                    "delivery_mode": "background",
                    "verified": false,
                    "effect": "unverifiable",
                }))
            }
            other => {
                let reason = match (other, &reply) {
                    (Some(ElectronDragReply::Refused { reason }), _) => reason,
                    (_, Err(error)) => error.to_string(),
                    (_, Ok(text)) => format!("unexpected inspector reply: {text}"),
                };
                cua_driver_core::delivery::background_unavailable_result(
                    format!("{ELECTRON_BACKGROUND_DRAG_UNAVAILABLE} ({reason})"),
                    "background_unavailable",
                    "the Electron app's main process could not take the drag",
                    serde_json::json!({
                        "effect": "refused",
                        "event_kind": "mouse_drag",
                        "reason": "electron_main_process_unavailable",
                        "requires": ["delivery_mode:foreground", "window_id"],
                    }),
                )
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

/// A posted drag, and its release if a session can still show after it.
type SentDrag = (BackgroundDrag, Option<Released>);

/// The release of a background drag that ran without a drag-and-drop session.
struct Released {
    at: std::time::Instant,
    /// The target's windows at the dragging level before the gesture.
    before: std::collections::HashSet<u32>,
}

impl Released {
    /// How long after the release a session can still show.
    const LATE: std::time::Duration = std::time::Duration::from_millis(100);
    const POLL: std::time::Duration = std::time::Duration::from_millis(4);

    /// Whether a drag-and-drop session showed only after the release: it is
    /// sliding its image back, and nothing dropped.
    fn session_showed(&self, pid: i32) -> bool {
        let left = Self::LATE.saturating_sub(self.at.elapsed());
        poll_until(left, Self::POLL, || {
            (!drag_image_windows(pid).is_subset(&self.before)).then_some(())
        })
        .is_some()
    }
}

/// Show each dispatched pointer position on the agent cursor.
fn observe(cursor_key: String) -> impl FnMut(f64, f64) {
    move |x, y| {
        crate::cursor::overlay::send_command(
            cursor_key.clone(),
            cursor_overlay::track_pointer_command(x, y),
        );
    }
}

/// Wait (up to 2 s) until `pid` shows no drag image, so a drag-and-drop
/// session started by a foreground drag has finished dropping, then let AppKit
/// settle briefly. A drag that started no session returns almost at once.
fn await_drag_session_end(pid: i32) {
    // The HID release has already had its own 100 ms to drain.
    // Only a visible drag image needs the additional drop settle.
    if drag_image_windows(pid).is_empty() {
        return;
    }
    let ms = std::time::Duration::from_millis;
    poll_until(ms(2000), ms(50), || {
        drag_image_windows(pid).is_empty().then_some(())
    });
    std::thread::sleep(std::time::Duration::from_millis(150));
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

fn drag_and_drop_session_result(pid: i32, wid: u32, suffix: String) -> ToolResult {
    cua_driver_core::delivery::background_unavailable_result(
        format!(
            "The background drag in pid {pid} window {wid} started a macOS drag-and-drop \
             session (for example reordering a list, moving a file or dragging page content), \
             and the session did not end at the drop point while the driver held it there, so \
             the drop did not land at the requested point. Look for a route that is not a drag \
             (a Move Up/Down button or menu item, a context-menu command, a keyboard shortcut, \
             cut and paste). If the drag is the only route and the user allows the window to \
             come forward, retry with delivery_mode:\"foreground\".{suffix}"
        ),
        "background_unavailable",
        "drag-and-drop sessions follow the hardware pointer on macOS",
        serde_json::json!({
            "effect": "no_drop",
            "event_kind": "mouse_drag",
            "reason": "drag_and_drop_session",
            "requires": ["delivery_mode:foreground", "window_id"],
        }),
    )
}

fn delivery_failed(error: anyhow::Error) -> ToolResult {
    input_refusal(&error).unwrap_or_else(|| ToolResult::error(format!("drag failed: {error}")))
}

fn window_id_required(foreground: bool) -> ToolResult {
    let mode = if foreground {
        "foreground"
    } else {
        "background"
    };
    ToolResult::error(format!(
        "A {mode} drag on macOS needs window_id: the gesture is addressed to one exact \
         window. Read it from list_windows or get_window_state and retry."
    ))
    .with_structured(serde_json::json!({
        "code": "window_id_required",
        "effect": "refused"
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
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
            let structured = result.structured_content.expect("structured refusal");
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
        assert_eq!(failure.is_error, Some(true));
        let structured = failure.structured_content.expect("structured refusal");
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
        assert_eq!(mismatch.is_error, Some(true));
        let mismatch_structured = mismatch.structured_content.expect("structured refusal");
        assert_eq!(mismatch_structured["code"], "window_pid_mismatch");
        assert_eq!(mismatch_structured["effect"], "refused");
        assert_eq!(mismatch_structured["dispatched"], false);
        assert_eq!(mismatch_structured["pid"], 42);
        assert_eq!(mismatch_structured["window_id"], 122);
        assert_eq!(mismatch_structured["owner_pid"], 99);
        assert_eq!(mismatch_structured["owner_app_name"], "Browser");

        let other = delivery_failed(anyhow::anyhow!("window never focused"));
        assert_eq!(other.is_error, Some(true));
        assert!(other.structured_content.is_none());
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

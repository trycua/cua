// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! niri as a [`WaylandCompositor`]: only floating windows have a place, every
//! connection is attested, and pointer input is rechecked against the layout.

use super::*;
use crate::capture::rgba_frame;
use crate::input::Request;
use crate::routes::Outcome;
use crate::wayland::compositor::{Bounds, Focused, Listing, WaylandCompositor};
use crate::wayland::gate::{AimedPoint, InputGate, PointerTarget};
use crate::wayland::keyboard_route::{Keyboard, KeyboardVia};
use crate::wayland::text_keys::{chord_keysym, key_to_keysym, partition_modifiers};
use crate::wayland::windows::{apply_pid_filter, window_info};
use cua_driver_core::image_utils::RgbaFrame;

pub(in crate::wayland) struct Adapter;

/// `run` in a niri session.
fn here<T>(run: impl FnOnce() -> Result<T>) -> Outcome<T> {
    Outcome::when(is_session(), run)
}

fn bounds(window: &super::Window) -> Option<Bounds> {
    let rect = window.placement.as_ref().ok()?.rect;
    Some((rect.x, rect.y, rect.width, rect.height))
}

impl WaylandCompositor for Adapter {
    fn detect(&self) -> bool {
        is_session()
    }

    fn list_windows(&self, pid: Option<u32>) -> Outcome<Listing> {
        here(|| {
            let scene = ipc()
                .scene()
                .context("niri window enumeration unavailable")?;
            let windows = scene
                .windows()?
                .into_iter()
                .map(|w| {
                    let bounds = bounds(&w).unwrap_or_default();
                    window_info(w.id, w.pid, w.app_id, w.title, w.on_screen, bounds)
                })
                .collect();
            Ok(Listing::with_frame(
                apply_pid_filter(windows, pid),
                screen_frame_in(&scene),
            ))
        })
    }

    /// Only a placed floating niri window has geometry. A tiled one has
    /// none, and no title or app-id match may supply it.
    fn window_bounds(&self, id: u64) -> Outcome<Option<Bounds>> {
        Outcome::Done(window_for_id(id).ok().as_ref().and_then(bounds))
    }

    fn window_pid(&self, id: u64) -> Outcome<Option<u32>> {
        here(|| Ok(window_for_id(id).ok().and_then(|window| window.pid)))
    }

    fn focused_pid(&self) -> Outcome<Option<u32>> {
        here(|| {
            let windows = list_windows().unwrap_or_default();
            Ok(windows
                .into_iter()
                .find(|window| window.focused)
                .and_then(|window| window.pid))
        })
    }

    fn window_in_use(&self, pid: u32) -> Outcome<Option<u64>> {
        Outcome::Done(window_in_use(pid))
    }

    fn unplaced_refusal(&self, id: u64) -> Option<anyhow::Error> {
        tiled_refusal(id)
    }

    fn desktop_frame_refusal(&self, id: u64) -> Option<anyhow::Error> {
        Some(desktop_frame_window_refusal(id))
    }

    /// A niri id never enters the foreign-toplevel title route: focus the
    /// exact window and read the focus back.
    fn activate(&self, req: Request<'_>, id: u64, pid: Option<u32>) -> Outcome<()> {
        here(|| activate(req, id, pid))
    }

    fn focus(
        &self,
        req: Request<'_>,
        target: cua_driver_core::desktop_state::Window,
    ) -> Outcome<Focused> {
        here(|| {
            crate::interaction::take_focus(
                ipc().for_input(req),
                |ipc| save_focus(ipc, target.pid, target.id),
                |ipc, saved| match saved {
                    Some(saved) => focus_saved(ipc, saved, FOCUS_CONFIRM_TIMEOUT),
                    None => activate(req, target.id, Some(target.pid)),
                },
                restore_saved,
            )
            .map(Focused::Held)
        })
    }

    fn holds_keyboard(&self, id: u64) -> Option<bool> {
        Some(keyboard_focus().ok()? == Some(id))
    }

    fn capture_window(&self, id: u64, pid: Option<u32>) -> Outcome<RgbaFrame> {
        here(|| window_capture(id, pid))
    }

    fn capture_display(&self) -> Outcome<RgbaFrame> {
        here(|| Ok(rgba_frame(display_capture(None)?.pixels)))
    }

    fn capture_output(&self, name: &str) -> Outcome<image::RgbaImage> {
        display_capture(Some(name))
            .map(|capture| capture.pixels)
            .into()
    }

    fn desktop_snapshot(&self) -> Result<DesktopSnapshot> {
        desktop_snapshot()
    }

    fn screen_report(&self) -> Result<(DesktopFrame, Vec<Monitor>)> {
        screen_report()
    }

    /// Only outputs are queried: the gate rechecks this inside a double click.
    fn pointer_space(&self) -> Result<Option<Bounds>> {
        pointer_space().map(Some)
    }

    fn attests_connections(&self) -> Option<&'static str> {
        Some("niri")
    }

    fn connect(&self) -> Result<wayland_client::Connection> {
        Ok(wayland_client::Connection::from_socket(
            attested_wayland_socket()?,
        )?)
    }

    fn aim(&self, id: u64, local: Option<(i32, i32)>) -> Outcome<AimedPoint> {
        let (x, y) = match local {
            Some(point) => point,
            None => match window_for_id(id).ok().as_ref().and_then(bounds) {
                Some((_, _, width, height)) => ((width / 2) as i32, (height / 2) as i32),
                None => {
                    return Outcome::Refused(anyhow!(
                        "foreground_unavailable: niri reports no on-screen place for window {id}; pass a point inside a floating window"
                    ))
                }
            },
        };
        aim(id, x, y).into()
    }

    fn aim_with_frame(
        &self,
        id: u64,
        (x, y): (i32, i32),
    ) -> Outcome<(AimedPoint, Option<(i32, i32)>)> {
        aim_with_frame_point(id, x, y).into()
    }

    /// The pointer gate focuses the window once the action is admitted.
    fn raises_for_pointer(&self) -> bool {
        true
    }

    fn pointer_gate(
        &self,
        req: Request<'_>,
        target: PointerTarget,
        space: Bounds,
        points: &[AimedPoint],
    ) -> Result<Option<Box<dyn InputGate>>> {
        prepare_target(req, target, space, points)
    }

    /// niri's own keymap, over its IPC.
    fn send_keys(
        &self,
        req: Request<'_>,
        window: Option<u64>,
        keys: Keyboard<'_>,
    ) -> Outcome<KeyboardVia> {
        here(|| {
            let target = window.or_else(|| req.target.map(|target| target.id));
            match keys {
                Keyboard::Text(text) => keyboard::type_text(req, target, text)?,
                Keyboard::Key(key) => keyboard::press(req, target, &[], &key_to_keysym(key))?,
                Keyboard::Chord(keys) => {
                    let (mods, key) = partition_modifiers(keys)?;
                    keyboard::press(req, target, &mods, &chord_keysym(&key))?;
                }
            }
            Ok(KeyboardVia::Niri)
        })
    }

    fn health_note(&self) -> Option<String> {
        health_note()
    }

    fn typing_budget(&self, keys: usize) -> Option<Duration> {
        Some(keyboard::call_budget(keys))
    }

    /// The detent approximation the synthetic-seat route documents. Other
    /// compositors keep one per page, which no run has measured against.
    fn page_detents(&self) -> usize {
        crate::wayland::agent_seat::PAGE_WHEEL_DETENTS
    }
}

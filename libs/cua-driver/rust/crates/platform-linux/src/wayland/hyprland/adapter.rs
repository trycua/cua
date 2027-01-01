// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Hyprland as a [`WaylandCompositor`]: windows are exact client addresses,
//! and toplevel export copies one without raising it.

use super::*;
use crate::input::Request;
use crate::routes::Outcome;
use crate::wayland::capture::surface_identity_unproven;
use crate::wayland::compositor::{Bounds, Listing, PointerProbe, WaylandCompositor};
use crate::wayland::windows::{apply_pid_filter, window_info};
use crate::x11::WindowInfo;

pub(in crate::wayland) struct Adapter;

impl WaylandCompositor for Adapter {
    fn detect(&self) -> bool {
        crate::wayland::is_wayland() && is_session()
    }

    fn list_windows(&self, pid: Option<u32>) -> Outcome<Listing> {
        Outcome::when(is_session(), || {
            let unavailable = "Hyprland window enumeration unavailable";
            let monitors: Vec<_> = query("j/monitors").context(unavailable)?;
            let windows = windows_on(&monitors).context(unavailable)?;
            let windows = windows.into_iter().map(listed).collect();
            let displays: Option<Vec<_>> = monitors.into_iter().map(listed_display).collect();
            let displays = displays.context("invalid Hyprland monitor geometry");
            let frame = displays.and_then(|m| desktop_frame_from_monitors(&m));
            Ok(Listing::with_frame(apply_pid_filter(windows, pid), frame))
        })
    }

    /// No title, app-id, X11 or other compositor match may stand in for an
    /// explicit client address that is gone.
    fn window_bounds(&self, id: u64) -> Outcome<Option<Bounds>> {
        Outcome::Done(window_for_address(id).map(|w| (w.x, w.y, w.width, w.height)))
    }

    fn window_pid(&self, id: u64) -> Outcome<Option<u32>> {
        Outcome::when(is_session(), || {
            Ok(window_for_address(id).map(|window| window.pid))
        })
    }

    fn focused_pid(&self) -> Outcome<Option<u32>> {
        Outcome::when(is_session(), || Ok(active_window_pid().ok().flatten()))
    }

    fn window_in_use(&self, pid: u32) -> Outcome<Option<u64>> {
        Outcome::Done(window_in_use(pid))
    }

    /// A full compositor address must never enter the generic protocol-id or
    /// title-matching route. This observation-only adapter can attest an
    /// already-active target, but cannot switch focus to a different one.
    fn activate(&self, _req: Request<'_>, id: u64, pid: Option<u32>) -> Outcome<()> {
        Outcome::when(self.detect(), || {
            anyhow::ensure!(
                target_is_active(id, pid)?,
                "foreground_unavailable: exact-address Hyprland activation is not implemented; refusing title-based activation"
            );
            Ok(())
        })
    }

    fn capture_window(&self, id: u64, pid: Option<u32>) -> Outcome<RgbaFrame> {
        capture(id, pid)
            .map_err(|error| {
                tracing::debug!("Hyprland target capture refused: {error:#}");
                surface_identity_unproven(
                    id,
                    "Hyprland target identity or toplevel export could not be verified",
                )
            })
            .into()
    }

    fn capture_display(&self) -> Outcome<RgbaFrame> {
        if !is_session() {
            return Outcome::NotApplicable;
        }
        Outcome::optional(composite_desktop_capture().transpose())
    }

    fn capture_output(&self, name: &str) -> Outcome<image::RgbaImage> {
        crate::wayland::capture::grim_output(name).into()
    }

    fn display_transform(&self) -> Result<u32> {
        single_output_transform()
    }

    fn desktop_snapshot(&self) -> Result<DesktopSnapshot> {
        desktop_snapshot()
    }

    fn capture_layout(&self) -> Result<(DesktopFrame, bool)> {
        desktop_capture_plan(&query::<Vec<_>>("j/monitors")?)
    }

    fn screen_report(&self) -> Result<(DesktopFrame, Vec<os::Monitor>)> {
        screen_report()
    }

    fn pointer_space(&self) -> Result<Option<Bounds>> {
        pointer_space()
    }

    /// The real pointer, in the desktop-frame coordinates that
    /// `get_desktop_state` and desktop actions use.
    fn cursor_position(&self) -> Outcome<(i32, i32)> {
        cursor_position()
            .and_then(|pos| Ok(cursor_in_frame(&desktop_frame()?, pos)))
            .map_err(|e| anyhow::anyhow!("Could not read the Hyprland pointer position: {e:#}"))
            .into()
    }

    /// The window's own output and scale, as Chromium reports its bounds.
    fn browser_bounds(&self, id: u64) -> Outcome<Option<[f64; 4]>> {
        Outcome::Done(browser_bounds(id))
    }

    fn records_desktop(&self) -> bool {
        true
    }

    fn pointer_probe(&self) -> Option<&dyn PointerProbe> {
        Some(self)
    }
}

/// For the presence shape probe only.
impl PointerProbe for Adapter {
    fn windows(&self) -> Result<Vec<WindowInfo>> {
        let mut windows = list_windows()?;
        windows.retain(|window| window.visible);
        windows.sort_by_key(|window| window.focus_order);
        Ok(windows.into_iter().map(listed).collect())
    }

    fn position(&self) -> Result<(f64, f64)> {
        cursor_position()
    }

    fn warp(&self, x: f64, y: f64) -> Result<()> {
        move_cursor(x, y)
    }
}

fn listed(w: Window) -> WindowInfo {
    let bounds = (w.x, w.y, w.width, w.height);
    window_info(w.address, Some(w.pid), w.app_id, w.title, w.visible, bounds)
}

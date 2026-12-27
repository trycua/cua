// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

// ── set_window_frame ──────────────────────────────────────────────────────

fn outer_frame_for_visible_request(
    requested: (i32, i32, i32, i32),
    outer_before: (i32, i32, i32, i32),
    visible_before: (i32, i32, i32, i32),
) -> Result<(i32, i32, i32, i32), String> {
    let (requested_x, requested_y, requested_width, requested_height) = requested;
    let (outer_x, outer_y, outer_width, outer_height) = outer_before;
    let (visible_x, visible_y, visible_width, visible_height) = visible_before;
    let left = i64::from(visible_x) - i64::from(outer_x);
    let top = i64::from(visible_y) - i64::from(outer_y);
    let right = i64::from(outer_x) + i64::from(outer_width)
        - (i64::from(visible_x) + i64::from(visible_width));
    let bottom = i64::from(outer_y) + i64::from(outer_height)
        - (i64::from(visible_y) + i64::from(visible_height));
    let adjusted = (
        i64::from(requested_x) - left,
        i64::from(requested_y) - top,
        i64::from(requested_width) + left + right,
        i64::from(requested_height) + top + bottom,
    );
    if adjusted.2 <= 0 || adjusted.3 <= 0 {
        return Err("visible-frame adjustment produced a non-positive outer size".to_owned());
    }
    let to_i32 = |value: i64| {
        i32::try_from(value)
            .map_err(|_| "visible-frame adjustment exceeded Windows coordinate range".to_owned())
    };
    Ok((
        to_i32(adjusted.0)?,
        to_i32(adjusted.1)?,
        to_i32(adjusted.2)?,
        to_i32(adjusted.3)?,
    ))
}

use cua_driver_core::{action_record::ActionTransport, os_backend::FrameReadback};
pub(super) fn set_frame(
    input: cua_driver_contract::SetWindowFrameInput,
) -> Result<FrameReadback, String> {
    use windows::Win32::{
        Foundation::{HWND, RECT},
        Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS},
        UI::WindowsAndMessaging::{
            GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow, IsZoomed, SetWindowPos,
            SWP_NOACTIVATE, SWP_NOZORDER,
        },
    };

    let to_i32 = |name: &str, value: f64| -> Result<i32, String> {
        let rounded = value.round();
        if rounded < i32::MIN as f64 || rounded > i32::MAX as f64 {
            Err(format!(
                "{name} is out of range for a Windows window coordinate"
            ))
        } else {
            Ok(rounded as i32)
        }
    };
    let x = to_i32("x", input.x)?;
    let y = to_i32("y", input.y)?;
    let width = to_i32("width", input.width)?;
    let height = to_i32("height", input.height)?;
    if width <= 0 || height <= 0 {
        return Err("width/height must round to positive Windows window sizes".to_owned());
    }
    let hwnd = HWND(input.window_id as usize as *mut std::ffi::c_void);
    if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return Err(format!(
            "window_id {} is closed, stale, or invalid",
            input.window_id
        ));
    }
    let mut owner_pid = 0_u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner_pid)) };
    if owner_pid != input.pid {
        return Err(format!(
            "window_id {} belongs to pid {owner_pid}, not pid {}",
            input.window_id, input.pid
        ));
    }
    if unsafe { IsIconic(hwnd).as_bool() } {
        return Err(format!(
            "window_id {} is minimized; restore it with bring_to_front before setting its frame",
            input.window_id
        ));
    }
    if unsafe { IsZoomed(hwnd).as_bool() } {
        return Err(format!(
            "window_id {} is maximized; restore it before setting its frame",
            input.window_id
        ));
    }
    let read_frames = |hwnd: HWND| -> Result<_, String> {
        let mut outer = RECT::default();
        unsafe { GetWindowRect(hwnd, &mut outer) }
            .map_err(|error| format!("could not read the current window frame: {error}"))?;
        let outer = (
            outer.left,
            outer.top,
            outer.right - outer.left,
            outer.bottom - outer.top,
        );
        let mut visible = RECT::default();
        let visible = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut visible as *mut RECT as *mut _,
                std::mem::size_of::<RECT>() as u32,
            )
        }
        .ok()
        .map(|()| {
            (
                visible.left,
                visible.top,
                visible.right - visible.left,
                visible.bottom - visible.top,
            )
        })
        .filter(|(_, _, width, height)| *width > 0 && *height > 0)
        .unwrap_or(outer);
        Ok((outer, visible))
    };
    let (outer_before, before) = read_frames(hwnd)?;
    let requested = (x, y, width, height);
    let outer_requested = outer_frame_for_visible_request(requested, outer_before, before)?;
    let mutation_error = unsafe {
        SetWindowPos(
            hwnd,
            None,
            outer_requested.0,
            outer_requested.1,
            outer_requested.2,
            outer_requested.3,
            SWP_NOACTIVATE | SWP_NOZORDER,
        )
    }
    .err()
    .map(|error| format!("SetWindowPos failed: {error}"));

    let ms = std::time::Duration::from_millis;
    let deadline = std::time::Instant::now() + ms(240);
    let mut observed = None;
    // The feed reports every move of the window. DWM may follow a little later.
    cua_driver_core::desktop_state::desktop().await_fact(deadline, ms(40), ms(40), || {
        observed = read_frames(hwnd)
            .ok()
            .map(|(_, visible)| visible)
            .or(observed);
        (observed == Some(requested)).then_some(())
    });
    let changed = observed.is_some_and(|observed| before != observed);
    let confirmed = observed == Some(requested);
    Ok(FrameReadback {
              transport: ActionTransport::WindowsSetWindowPos,
              confirmed, changed,
              evidence: observed.map(|_| if confirmed { "DWM visible-frame bounds matched the requested frame" }
                  else { "DWM visible-frame bounds did not match the requested frame" }),
              detail: format!("requested_visible={requested:?} requested_outer={outer_requested:?} observed_visible={observed:?} mutation_error={mutation_error:?}"),
           })
}

#[cfg(test)]
mod set_window_frame_geometry_tests {
    use super::outer_frame_for_visible_request;

    #[test]
    fn compensates_for_invisible_resize_borders() {
        assert_eq!(
            outer_frame_for_visible_request(
                (65, 52, 872, 626),
                (40, 40, 886, 633),
                (47, 40, 872, 626),
            )
            .unwrap(),
            (58, 52, 886, 633)
        );
    }

    #[test]
    fn leaves_outer_request_unchanged_when_dwm_bounds_are_unavailable() {
        assert_eq!(
            outer_frame_for_visible_request(
                (-25, 10, 640, 480),
                (20, 30, 800, 600),
                (20, 30, 800, 600),
            )
            .unwrap(),
            (-25, 10, 640, 480)
        );
    }
}

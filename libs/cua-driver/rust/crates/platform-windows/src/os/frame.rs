// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Move and size a window with `SetWindowPos`, by the frame a person sees.

use super::observe::Window;
use cua_driver_core::{
    desktop_state::desktop,
    os_backend::{whole_pixels, FrameReadback, Rect, Refusal, RefusalCode, Verified},
};
use std::time::{Duration, Instant};
use windows::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS},
    UI::WindowsAndMessaging::{
        GetWindowRect, IsIconic, IsZoomed, SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER,
    },
};

/// How long the window may take to move, and the gap between two reads. DWM
/// may follow the event that reports the move a little later.
const SETTLE: Duration = Duration::from_millis(240);
const READ_GAP: Duration = Duration::from_millis(40);

/// The frame to write so that the visible one is `requested`: a window's own
/// rectangle also holds its invisible resize borders. `None` when it does not
/// fit a window coordinate.
fn outer_frame(requested: [i32; 4], outer: [i32; 4], visible: [i32; 4]) -> Option<[i32; 4]> {
    let wide = |frame: [i32; 4]| frame.map(i64::from);
    let ([x, y, width, height], outer, visible) = (wide(requested), wide(outer), wide(visible));
    let (left, top) = (visible[0] - outer[0], visible[1] - outer[1]);
    let to = [
        x - left,
        y - top,
        width + outer[2] - visible[2],
        height + outer[3] - visible[3],
    ];
    if to[2] <= 0 || to[3] <= 0 {
        return None;
    }
    let mut fitted = [0; 4];
    for (slot, value) in fitted.iter_mut().zip(to) {
        *slot = i32::try_from(value).ok()?;
    }
    Some(fitted)
}

fn sides(rect: RECT) -> [i32; 4] {
    [
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
    ]
}

/// The window's own rectangle and the visible one.
fn read(hwnd: HWND) -> windows::core::Result<([i32; 4], [i32; 4])> {
    let mut outer = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut outer) }?;
    let mut visible = RECT::default();
    let asked = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut visible as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
    };
    let visible = asked
        .ok()
        .map(|()| sides(visible))
        .filter(|[_, _, width, height]| *width > 0 && *height > 0);
    let outer = sides(outer);
    Ok((outer, visible.unwrap_or(outer)))
}

pub(crate) fn set(window: &Window, to: Rect) -> Result<FrameReadback, Refusal> {
    let failed = |why: &'static str| Refusal::new(RefusalCode::OperationFailed, why);
    let to = whole_pixels(to)?;
    let hwnd = HWND(window.target().window.0 as usize as *mut std::ffi::c_void);
    if unsafe { IsIconic(hwnd).as_bool() } {
        return Err(Refusal::new(
            RefusalCode::WindowMinimized,
            "the window is minimized",
        ));
    }
    if unsafe { IsZoomed(hwnd).as_bool() } {
        return Err(failed("the window is maximized; restore it first").reason("window_maximized"));
    }
    let (outer, before) =
        read(hwnd).map_err(|error| Refusal::failed(format!("the frame is unreadable: {error}")))?;
    let [x, y, width, height] = outer_frame(to, outer, before)
        .ok_or_else(|| failed("the window's borders leave no room for the requested frame"))?;
    let flags = SWP_NOACTIVATE | SWP_NOZORDER;
    let refused = unsafe { SetWindowPos(hwnd, None, x, y, width, height, flags) }.err();
    let mut after = None;
    desktop().await_fact(Instant::now() + SETTLE, READ_GAP, READ_GAP, || {
        after = read(hwnd).ok().map(|(_, visible)| visible).or(after);
        (after == Some(to)).then_some(())
    });
    Ok(FrameReadback {
        requested: to.map(f64::from),
        before: Some(before.map(f64::from)),
        after: after.map(|frame| frame.map(f64::from)),
        tolerance: 0.0,
        errors: refused
            .map(|error| format!("SetWindowPos failed: {error}"))
            .into_iter()
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::outer_frame;

    #[test]
    fn the_written_frame_makes_up_for_invisible_borders() {
        let (outer, visible) = ([40, 40, 886, 633], [47, 40, 872, 626]);
        assert_eq!(
            outer_frame([65, 52, 872, 626], outer, visible),
            Some([58, 52, 886, 633])
        );
        // Without DWM's rectangle the two are one.
        let same = [20, 30, 800, 600];
        assert_eq!(
            outer_frame([-25, 10, 640, 480], same, same),
            Some([-25, 10, 640, 480])
        );
        assert_eq!(outer_frame([i32::MIN, 0, 640, 480], outer, visible), None);
    }
}

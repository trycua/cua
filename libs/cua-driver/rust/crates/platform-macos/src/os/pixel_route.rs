// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which way a window's pixel click goes. In the foreground the real pointer moves and clicks at
//! the HID tap, so toolkits that read it (Tk, Java) see the point. In the background it is routed
//! to the pid and the pointer stays, so such a toolkit refuses.

use cua_driver_core::os_backend::Refusal;

use crate::input::pointer_toolkit::{PointerReadingToolkit, ProcessToolkitInfo};

/// Transport for a background pixel click once any AX hit-test backend has
/// declined (or was not eligible).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PixelClickRoute {
    /// Routed to the pid, after the activation primer that keeps the first click from only
    /// focusing.
    BackgroundPid,
    /// AWT accepts native mouse events without the Chromium activation primer.
    BackgroundJavaAwt,
    /// A GTK 3 app is held active by the activation event and gets NSEvent-built mouse events.
    BackgroundAppKitActivated,
    /// Background delivery refused: the target's toolkit reads the hardware
    /// pointer, so a PID-routed event would land wherever the pointer is.
    RefuseBackground(PointerReadingToolkit),
}

/// GDK activates itself on any press but a plain left one, so the others keep the refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PointerGesture {
    LeftClick,
    Other,
}

pub(crate) fn pixel_click_route(
    has_window: bool,
    info: ProcessToolkitInfo,
    gesture: PointerGesture,
) -> PixelClickRoute {
    match info.pointer_reading {
        Some(PointerReadingToolkit::GdkQuartz)
            if has_window && gesture == PointerGesture::LeftClick =>
        {
            PixelClickRoute::BackgroundAppKitActivated
        }
        Some(toolkit) if has_window => PixelClickRoute::RefuseBackground(toolkit),
        None if has_window && info.java_awt => PixelClickRoute::BackgroundJavaAwt,
        _ => PixelClickRoute::BackgroundPid,
    }
}

/// Resolve the route for a live target, or refuse when the background can't reach it.
pub(crate) async fn resolve(
    pid: i32,
    window_id: Option<u32>,
    gesture: PointerGesture,
) -> Result<PixelClickRoute, Refusal> {
    let has_window = window_id.is_some();
    let info = if has_window {
        tokio::task::spawn_blocking(move || crate::input::pointer_toolkit::detect_info(pid))
            .await
            .unwrap_or_default()
    } else {
        ProcessToolkitInfo::default()
    };
    match pixel_click_route(has_window, info, gesture) {
        PixelClickRoute::RefuseBackground(toolkit) => Err(toolkit_refusal(pid, toolkit)),
        route => Ok(route),
    }
}

pub(crate) fn toolkit_refusal(pid: i32, toolkit: PointerReadingToolkit) -> Refusal {
    Refusal::background(format!("{}: {}", toolkit.name(), toolkit.why()))
        .reason("pointer_reading_toolkit")
        .target(pid as u32, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use PixelClickRoute::*;
    use PointerGesture::{LeftClick, Other};
    use PointerReadingToolkit::{GdkQuartz, Tk, Vcl};

    /// A toolkit that reads the real pointer refuses. Others keep the primed route whatever they
    /// are built with: an unfocused window swallows an unprimed first click.
    #[test]
    fn each_target_gets_the_route_its_toolkit_can_read() {
        let info = |pointer_reading, java_awt| ProcessToolkitInfo {
            pointer_reading,
            java_awt,
        };
        let native = info(None, false);
        let (window, none) = (true, false);
        for (has_window, info, gesture, route) in [
            (window, native, LeftClick, BackgroundPid),
            (window, native, Other, BackgroundPid),
            (window, info(None, true), LeftClick, BackgroundJavaAwt),
            (window, info(None, true), Other, BackgroundJavaAwt),
            (
                window,
                info(Some(Tk), false),
                LeftClick,
                RefuseBackground(Tk),
            ),
            (window, info(Some(Tk), true), Other, RefuseBackground(Tk)),
            (
                window,
                info(Some(Vcl), false),
                LeftClick,
                RefuseBackground(Vcl),
            ),
            (
                window,
                info(Some(GdkQuartz), false),
                LeftClick,
                BackgroundAppKitActivated,
            ),
            (
                window,
                info(Some(GdkQuartz), false),
                Other,
                RefuseBackground(GdkQuartz),
            ),
            (none, info(Some(Tk), false), LeftClick, BackgroundPid),
            (none, info(None, true), LeftClick, BackgroundPid),
        ] {
            let taken = pixel_click_route(has_window, info, gesture);
            assert_eq!(taken, route, "{has_window} {info:?} {gesture:?}");
        }
    }
}

// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::{capture::DisplayCoverage, routes::Backend};
use cua_driver_core::os_backend::{
    DesktopDetail, Display, Distorted, Monitors, RawCapture, RawDesktop, Refusal,
};
use cursor_overlay::capture_exclusion::{
    capture_excluding_overlays, AgentOverlayCapture, ResidualCheck,
};

/// The size of the X11 root window. WSLg and a headless Xwayland answer with
/// an empty root until an output is attached, which no caller can use (#2005).
pub(crate) fn x11_screen_size() -> anyhow::Result<(u32, u32)> {
    use x11rb::connection::Connection;
    use x11rb::rust_connection::RustConnection;
    let (conn, screen) = RustConnection::connect(None)
        .map_err(|e| anyhow::anyhow!("{e}{}", crate::no_display_hint()))?;
    let root = &conn.setup().roots[screen];
    let size = (root.width_in_pixels.into(), root.height_in_pixels.into());
    if size.0 == 0 || size.1 == 0 {
        anyhow::bail!(
            "X11 connected but reports a 0x0 root screen — no usable display geometry.{}",
            crate::no_display_hint()
        );
    }
    Ok(size)
}

pub(crate) fn display() -> Result<Display, Refusal> {
    if let Some((frame, outputs)) = crate::wayland::screen_report()? {
        return Ok(Display {
            width: frame.width.into(),
            height: frame.height.into(),
            unit: "points",
            scale: frame.scale,
            monitors: Some(Monitors {
                origin: (frame.x, frame.y),
                outputs,
            }),
        });
    }
    let (width, height) = x11_screen_size()?;
    Ok(Display {
        width: width.into(),
        height: height.into(),
        unit: "points",
        // X11 has no scale per monitor.
        scale: 1.0,
        monitors: None,
    })
}

pub(crate) fn capture_display() -> Result<RawDesktop, Refusal> {
    capture().map_err(|error| Refusal::failed(error.to_string()))
}

fn capture() -> anyhow::Result<RawDesktop> {
    let layout = crate::wayland::desktop_layout()?;
    let ((image, coverage), overlay) =
        capture_excluding_overlays(&crate::overlay_capture::OverlayExcluder, |_| {
            let capture = match &layout {
                Some(plan) if plan.composite => (
                    plan.backend.compose_display(&plan.frame)?,
                    DisplayCoverage::Screen,
                ),
                _ => crate::desktop::desktop().capture_display()?,
            };
            Ok::<_, anyhow::Error>((capture, ResidualCheck::Clean))
        })?;
    let native = image.dimensions()?;
    let screen = match &layout {
        Some(plan) => (plan.frame.width, plan.frame.height),
        // An output without a logical layout is acted on in its own pixels.
        None if crate::wayland::is_wayland() => native,
        None => x11_screen_size()?,
    };
    // No image leaves here across a lock, whatever becomes of it later.
    crate::interaction::admit_lock(cua_driver_core::screen_lock::LockScope::Capture, None)?;
    let mut windows = crate::wayland::list_windows_dispatch(None);
    windows.retain(|w| w.is_on_screen && w.pid.is_some_and(crate::proc_fs::is_process_live));
    let mut scale = None;
    if let Some(plan) = &layout {
        let live = crate::wayland::desktop_layout()?;
        anyhow::ensure!(
            live.is_some_and(|live| live.backend == plan.backend && live.frame == plan.frame),
            "the {:?} output layout changed during get_desktop_state; call it again",
            plan.backend,
        );
        plan.frame.rebase_windows(&mut windows);
        if matches!(plan.backend, Backend::KWin | Backend::Gnome) {
            scale = Some(plan.frame.scale);
        }
    }
    Ok(RawDesktop {
        capture: RawCapture { image, native },
        screen,
        scale,
        overlay: without_own_windows(coverage, overlay),
        detail: DesktopDetail::Session {
            windows: windows.iter().map(Into::into).collect(),
            distorted: layout
                .and_then(|plan| plan.distorted)
                .map(|distorted| Distorted {
                    by: format!("KWin {}", distorted.kwin_version),
                    outputs: distorted.outputs,
                }),
            legacy_windows_only: coverage == DisplayCoverage::X11WindowsOnly,
        },
    })
}

/// What happened to the agent cursor in a capture whose route may have left
/// the overlay out by itself, where the driver could not.
fn without_own_windows(
    coverage: DisplayCoverage,
    report: AgentOverlayCapture,
) -> AgentOverlayCapture {
    if coverage == DisplayCoverage::ScreenWithoutOwnWindows && !report.is_clean() {
        AgentOverlayCapture::excluded(crate::overlay_capture::KWIN_METHOD)
    } else {
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_capture_without_the_drivers_windows_is_reported_as_free_of_the_overlay() {
        let shown = || AgentOverlayCapture::not_excluded("drawn by the compositor");
        let clean = DisplayCoverage::ScreenWithoutOwnWindows;
        assert_eq!(
            without_own_windows(clean, shown()),
            AgentOverlayCapture::excluded("kwin_hide_caller_windows")
        );
        assert_eq!(
            without_own_windows(DisplayCoverage::Screen, shown()),
            shown()
        );
        // No overlay ran, so nothing was left out.
        let absent = AgentOverlayCapture::not_present;
        assert_eq!(without_own_windows(clean, absent()), absent());
    }
}

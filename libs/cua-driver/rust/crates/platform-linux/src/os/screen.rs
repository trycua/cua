// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

mod x11;

use crate::{capture::DisplayCoverage, routes::Backend, wayland};
use cua_driver_core::os::{
    DesktopDetail, Display, DisplayFrame, Distorted, Monitors, RawCapture, RawDesktop, Refusal,
};
use cursor_overlay::capture_exclusion::{
    capture_excluding_overlays, AgentOverlayCapture, ResidualCheck,
};

pub(crate) fn display() -> Result<Display, Refusal> {
    if let Some((frame, outputs)) = wayland::screen_report()? {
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
    Ok(x11::display(!wayland::is_wayland())?)
}

/// Wayland tells no client where the windows of others are, or which one is
/// in front.
pub(crate) fn visible_surfaces(
    filter: &cua_driver_core::CaptureFilter,
) -> Result<Vec<cua_driver_core::capture_filter::InputSurface>, Refusal> {
    let unavailable = |why: String| cua_driver_core::CaptureFilter::unavailable(why);
    if crate::desktop::desktop() != crate::desktop::Desktop::X11 {
        return Err(unavailable(
            "This Wayland compositor has no complete inventory of visible windows".into(),
        ));
    }
    crate::x11::visibility::input_surfaces(filter)
        .map_err(|error| unavailable(format!("Cannot list the X11 windows: {error}")))
}

pub(crate) fn capture_display(
    display_id: Option<&str>,
    filter: Option<&cua_driver_core::CaptureFilter>,
) -> Result<RawDesktop, Refusal> {
    if filter.is_some() && crate::desktop::desktop() != crate::desktop::Desktop::X11 {
        return Err(cua_driver_core::CaptureFilter::unavailable(
            "This Wayland compositor cannot bind a complete visible window inventory to the captured frame"));
    }
    let name = display_id.filter(|id| *id != "primary");
    let layout = wayland::desktop_layout(name.is_some())?;
    let selected = match (&layout, name) {
        (Some(plan), Some(id)) => Some(plan.frame.output(id)?),
        _ => None,
    };
    // A default X11 capture already carries the root dimensions. RandR is
    // only needed to select a connector inside that image.
    let x11 = if name.is_some() && layout.is_none() && !wayland::is_wayland() {
        Some(x11::display(true)?)
    } else {
        None
    };
    let target = match (&layout, &x11) {
        (Some(plan), _) => Some(selected.as_ref().unwrap_or(&plan.frame).geometry()),
        (_, Some(root)) => Some(root.frame(name)?),
        _ => {
            if let Some(id) = name {
                return Err(Refusal::display_unavailable(id));
            }
            None
        }
    };
    let ((mut image, coverage), overlay) =
        capture_excluding_overlays(&crate::overlay_capture::OverlayExcluder, |_| {
            let capture = match (filter, &layout) {
                (Some(filter), _) => crate::capture::filtered_x11(filter, None)
                    .map(|(image, _)| (image, DisplayCoverage::Screen))
                    .map_err(|error| {
                        cua_driver_core::CaptureFilter::unavailable(format!(
                            "Cannot filter the X11 capture: {error}"
                        ))
                    })?,
                (_, Some(plan)) if plan.composite => (
                    plan.backend
                        .compose_display(selected.as_ref().unwrap_or(&plan.frame))?,
                    DisplayCoverage::Screen,
                ),
                _ => crate::desktop::desktop().capture_display()?,
            };
            Ok::<_, anyhow::Error>((capture, ResidualCheck::Clean))
        })?;
    // A backend without a logical layout acts in the captured pixels.
    let frame = target.unwrap_or(DisplayFrame {
        origin: (0, 0),
        screen: image.dimensions()?,
        scale: 1.,
    });
    if name.is_some() {
        if let Some(root) = &x11 {
            image = root.frame(None)?.crop_output(image, frame)?;
            frame.check_current(x11::display(true)?.frame(name)?)?;
        } else if let Some(plan) = layout.as_ref().filter(|p| !p.composite) {
            image = plan.frame.geometry().crop_output(image, frame)?;
        }
    }
    // No image leaves here across a lock, whatever becomes of it later.
    crate::interaction::admit_lock(cua_driver_core::screen_lock::LockScope::Capture, None)?;
    let mut windows = wayland::list_windows_dispatch(None);
    windows.retain(|w| w.is_on_screen && w.pid.is_some_and(crate::proc_fs::is_process_live));
    let mut scale = name.map(|_| frame.scale);
    if let Some(plan) = &layout {
        let live = wayland::desktop_layout(name.is_some())?;
        if !live.is_some_and(|live| live.backend == plan.backend && live.frame == plan.frame) {
            return Err(Refusal::failed(format!(
                "the {:?} output layout changed during get_desktop_state; call it again",
                plan.backend,
            )));
        }
        if matches!(plan.backend, Backend::KWin | Backend::Gnome) {
            scale = Some(frame.scale);
        }
    }
    rebase_windows(&mut windows, frame.origin);
    if name.is_some() {
        windows.retain(|w| {
            w.x < frame.screen.0 as i32
                && w.y < frame.screen.1 as i32
                && i64::from(w.x) + i64::from(w.width) > 0
                && i64::from(w.y) + i64::from(w.height) > 0
        });
    }
    Ok(RawDesktop {
        capture: RawCapture::whole(image)?,
        display_id: display_id.unwrap_or("primary").into(),
        origin: frame.origin,
        screen: frame.screen,
        scale,
        overlay: without_own_windows(coverage, overlay),
        detail: DesktopDetail::Session {
            windows: windows.iter().map(Into::into).collect(),
            distorted: layout
                .and_then(|plan| plan.distorted)
                .and_then(|mut distorted| {
                    distorted
                        .outputs
                        .retain(|id| name.is_none_or(|selected| selected == id));
                    (!distorted.outputs.is_empty()).then(|| Distorted {
                        by: format!("KWin {}", distorted.kwin_version),
                        outputs: distorted.outputs,
                    })
                }),
            legacy_windows_only: coverage == DisplayCoverage::X11WindowsOnly,
        },
    })
}

/// List window geometry in the same local frame as the returned image.
pub(crate) fn rebase_windows(windows: &mut [crate::x11::WindowInfo], (x, y): (i32, i32)) {
    for window in windows.iter_mut().filter(|w| w.width > 0 && w.height > 0) {
        window.x = window.x.saturating_sub(x);
        window.y = window.y.saturating_sub(y);
    }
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

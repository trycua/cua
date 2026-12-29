// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::dpi;
use cua_driver_core::os::{
    DesktopDetail, Display, Monitor, Pointer, PointerSource, RawCapture, RawDesktop, Refusal,
};
use cursor_overlay::capture_exclusion::{capture_excluding_overlays, ResidualCheck};
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

fn report(monitors: Vec<dpi::Monitor>) -> Result<Display, Refusal> {
    let outputs = monitors
        .into_iter()
        .map(|m| {
            let (left, top, right, bottom) = m.bounds;
            Monitor {
                name: m.name,
                primary: m.primary,
                size: Some((right.abs_diff(left), bottom.abs_diff(top))),
                scale: m.scale,
                powered: true,
                frame_origin: Some((left, top)),
            }
        })
        .collect();
    Display::from_primary("pixels", outputs)
}

pub(crate) fn display() -> Result<Display, Refusal> {
    report(dpi::monitors())
}

pub(crate) fn pointer() -> Result<Option<Pointer>, Refusal> {
    let mut at = POINT::default();
    unsafe { GetCursorPos(&mut at) }.map_err(|error| Refusal::failed(error.to_string()))?;
    Ok(Some(Pointer {
        x: at.x.into(),
        y: at.y.into(),
        source: PointerSource::Os,
    }))
}

pub(crate) fn capture_display(display_id: Option<&str>) -> Result<RawDesktop, Refusal> {
    let frame = display()?.frame(display_id)?;
    let (image, overlay) = capture_excluding_overlays(&crate::overlay::CaptureExcluder, |_| {
        let image = crate::capture::screenshot_monitor(frame)?;
        Ok::<_, anyhow::Error>((image, ResidualCheck::Clean))
    })?;
    if display_id.is_some_and(|id| id != "primary") {
        frame.check_current(display()?.frame(display_id)?)?;
    }
    Ok(RawDesktop {
        capture: RawCapture::whole(image)?,
        display_id: display_id.unwrap_or("primary").into(),
        origin: frame.origin,
        screen: frame.screen,
        scale: Some(frame.scale),
        overlay,
        detail: DesktopDetail::Display,
    })
}

#[test]
fn monitor_names_select_physical_rectangles_independently_of_dpi_and_order() {
    let display = report(vec![
        dpi::Monitor {
            name: r"\\.\DISPLAY2".into(),
            primary: false,
            bounds: (-1920, -480, 0, 600),
            scale: 1.,
        },
        dpi::Monitor {
            name: r"\\.\DISPLAY1".into(),
            primary: true,
            bounds: (0, 0, 3840, 2160),
            scale: 2.,
        },
    ])
    .unwrap();
    assert_eq!(display.unit, "pixels");
    assert!(display.monitors.as_ref().unwrap().outputs[0].primary);
    let main = display.frame(None).unwrap();
    assert_eq!(
        (main.origin, main.screen, main.scale),
        ((0, 0), (3840, 2160), 2.)
    );
    assert_eq!(display.frame(Some("primary")).unwrap(), main);
    let second = display.frame(Some(r"\\.\DISPLAY2")).unwrap();
    assert_eq!(
        (second.origin, second.screen, second.scale),
        ((-1920, -480), (1920, 1080), 1.)
    );
    assert!(display.frame(Some("disconnected")).is_err());
}

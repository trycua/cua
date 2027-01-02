// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::{dpi, win32};
use cua_driver_core::os::{
    DesktopDetail, Display, Monitor, Pointer, PointerSource, RawCapture, RawDesktop, Refusal,
};
use cua_driver_core::{
    accessibility::Frame, active_context::Frontmost, capture_filter::CaptureWindow, ActiveContext,
    CaptureFilter,
};
use cursor_overlay::capture_exclusion::{capture_excluding_overlays, ResidualCheck};
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
use windows::Win32::{
    Foundation::{HWND, LPARAM, RECT, TRUE},
    UI::WindowsAndMessaging::{
        EnumWindows, GetForegroundWindow, GetShellWindow, GetWindowRect, GetWindowTextW, IsIconic,
        IsWindowVisible,
    },
};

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
    let mut display = Display::from_primary("pixels", outputs)?;
    // The desktop DC spans the virtual screen, so one copy can hold them all.
    if let Some(monitors) = &mut display.monitors {
        monitors.all_displays = true;
    }
    Ok(display)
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

pub(crate) fn capture_display(
    display_id: Option<&str>,
    filter: Option<&CaptureFilter>,
) -> Result<RawDesktop, Refusal> {
    let frame = display()?.frame(display_id)?;
    let (image, overlay) = capture_excluding_overlays(&crate::overlay::CaptureExcluder, |_| {
        let before = filter.map(visible_surfaces).transpose()?;
        let mut image = crate::capture::screenshot_monitor(frame)?;
        if let (Some(filter), Some(before)) = (filter, before) {
            let after = visible_surfaces(filter)?;
            let extent = Frame::Pixels(
                frame.origin.0,
                frame.origin.1,
                frame.screen.0,
                frame.screen.1,
            );
            filter.mask_stable(&mut image, extent, &before, &after)?;
        }
        Ok::<_, anyhow::Error>((image, ResidualCheck::Clean))
    })?;
    if filter.is_some() || display_id.is_some_and(|id| id != "primary") {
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

pub(super) fn identifiers(pid: u32) -> Vec<String> {
    let mut aliases = Vec::new();
    if let Some((name, _)) = win32::apps::process_name_and_path(pid) {
        aliases.push(name);
    }
    let package = win32::process_package_identity(pid);
    aliases.extend(package.app_user_model_id);
    aliases.extend(package.family_name);
    aliases
}

/// One HWND only. No UI Automation object or COM apartment is needed.
pub(super) fn frontmost() -> Option<Frontmost> {
    let handle = unsafe { GetForegroundWindow() };
    let id = handle.0 as u64;
    let pid = win32::window_owner_pid(id)?;
    let hosted_pid = win32::windows::hosted_app_pid(pid, id);
    let mut aliases = identifiers(hosted_pid.unwrap_or(pid));
    let app_name = aliases.first().cloned();
    let bundle_id = aliases.get(1).cloned().or_else(|| app_name.clone());
    if hosted_pid.is_some() {
        aliases.extend(identifiers(pid));
    }
    let mut title = [0_u16; 4096];
    let n = unsafe { GetWindowTextW(handle, &mut title) };
    let bounds = rectangle(handle).ok();
    if unsafe { GetForegroundWindow() } != handle || win32::window_owner_pid(id) != Some(pid) {
        return None;
    }
    Some(Frontmost {
        context: ActiveContext {
            frontmost_pid: Some(pid),
            frontmost_window_id: Some(id),
            app_name,
            bundle_id,
            window_title: (n > 0).then(|| String::from_utf16_lossy(&title[..n as usize])),
            ..Default::default()
        },
        aliases,
        hosted_pid,
        bounds,
    })
}

fn rectangle(handle: HWND) -> Result<Frame, Refusal> {
    let mut bounds = RECT::default();
    unsafe { GetWindowRect(handle, &mut bounds) }
        .map_err(|_| CaptureFilter::unavailable("Cannot read a visible window rectangle"))?;
    Ok(Frame::Pixels(
        bounds.left,
        bounds.top,
        bounds.right.abs_diff(bounds.left),
        bounds.bottom.abs_diff(bounds.top),
    ))
}

/// Include untitled and immersive surfaces as well as ordinary app windows.
/// A packaged app and its system host share the same painted rectangle.
fn visible_surfaces(filter: &CaptureFilter) -> Result<Vec<CaptureWindow>, Refusal> {
    unsafe extern "system" fn visit(window: HWND, data: LPARAM) -> windows::core::BOOL {
        // SAFETY: EnumWindows is synchronous. Only this callback accesses the vector.
        unsafe { &mut *(data.0 as *mut Vec<u64>) }.push(window.0 as u64);
        TRUE
    }
    if !dpi::current_thread_uses_per_monitor_v2() {
        return Err(CaptureFilter::unavailable(
            "Physical window coordinates are unavailable",
        ));
    }
    let mut desktop = Vec::<u64>::new();
    unsafe {
        EnumWindows(
            Some(visit),
            LPARAM(std::ptr::from_mut(&mut desktop) as isize),
        )
    }
    .map_err(|_| CaptureFilter::unavailable("Cannot enumerate visible windows"))?;
    let mut handles = win32::windows::top_level_handles();
    let visible = |&id: &u64| unsafe { IsWindowVisible(HWND(id as *mut _)) }.as_bool();
    desktop.retain(visible);
    handles.retain(visible);
    let mut windows = Vec::new();
    for id in crate::capture_order::front_to_back(&desktop, handles)? {
        let handle = HWND(id as *mut _);
        if unsafe { IsIconic(handle) }.as_bool()
            || win32::windows::window_is_cloaked(handle) == Some(true)
            || !filter.include_window_ids.is_empty()
                && !filter.has_exclusions()
                && (handle == unsafe { GetShellWindow() } || win32::is_desktop_worker_host(id))
        {
            continue;
        }
        let bounds = rectangle(handle)?;
        let [_, _, width, height] = bounds.sides();
        if width == 0. || height == 0. {
            continue;
        }
        let owner = win32::window_owner_pid(id)
            .ok_or_else(|| CaptureFilter::unavailable("Cannot verify a window owner"))?;
        for pid in std::iter::once(owner).chain(win32::windows::hosted_app_pid(owner, id)) {
            windows.push(CaptureWindow {
                id,
                pid: Some(pid),
                bounds,
                identifiers: if filter.exclude_bundle_ids.is_empty() {
                    Vec::new()
                } else {
                    identifiers(pid)
                },
            });
        }
    }
    Ok(windows)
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
    let all = display.frame(Some("all")).unwrap();
    assert_eq!(
        (all.origin, all.screen, all.scale),
        ((-1920, -480), (5760, 2640), 2.)
    );
}

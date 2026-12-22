// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::tools::set_window_frame::parking;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

use core_graphics::display::CGDisplayBounds;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Sel};
use objc2::{msg_send, msg_send_id, sel};
use objc2_foundation::{NSArray, NSPoint, NSSize, NSString};

const MAX_DISPLAYS: usize = 8;
const MIN_EDGE: u32 = 640;
const MAX_EDGE: u32 = 7680;
const PIXELS_PER_INCH: f64 = 110.0;
const REFRESH_HZ: f64 = 60.0;
const VENDOR_ID: u32 = 0x0505;
const PRODUCT_ID: u32 = 0x5678;
const GLOBAL_QUEUE_PRIORITY_HIGH: isize = 2;

extern "C" {
    fn CGGetOnlineDisplayList(max_displays: u32, displays: *mut u32, count: *mut u32) -> i32;
    fn dispatch_get_global_queue(identifier: isize, flags: usize) -> *mut c_void;
}

struct Handle(Retained<AnyObject>);

unsafe impl Send for Handle {}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DisplayInfo {
    pub display_id: u32,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

static DISPLAYS: Mutex<Option<HashMap<u32, Handle>>> = Mutex::new(None);
// macOS identifies a display by vendor, product and serial, so a serial is
// never reused while the daemon runs.
static NEXT_SERIAL: AtomicU32 = AtomicU32::new(0x6001);

pub fn validate_size(width: u32, height: u32) -> Result<(), String> {
    for (label, edge) in [("width", width), ("height", height)] {
        if !(MIN_EDGE..=MAX_EDGE).contains(&edge) {
            return Err(format!(
                "{label} must be between {MIN_EDGE} and {MAX_EDGE} pixels, got {edge}"
            ));
        }
    }
    Ok(())
}

pub fn bounds_of(display_id: u32) -> DisplayInfo {
    let bounds = unsafe { CGDisplayBounds(display_id) };
    DisplayInfo {
        display_id,
        x: bounds.origin.x,
        y: bounds.origin.y,
        width: bounds.size.width,
        height: bounds.size.height,
    }
}

pub(crate) fn has_displays() -> bool {
    DISPLAYS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|m| !m.is_empty())
}

pub fn list() -> Vec<DisplayInfo> {
    let guard = DISPLAYS.lock().unwrap_or_else(|e| e.into_inner());
    let mut ids: Vec<u32> = guard
        .as_ref()
        .map(|map| map.keys().copied().collect())
        .unwrap_or_default();
    ids.sort_unstable();
    let mut online = [0u32; 32];
    let mut count = 0u32;
    let status = unsafe { CGGetOnlineDisplayList(32, online.as_mut_ptr(), &mut count) };
    if status != 0 {
        return Vec::new();
    }
    let online = &online[..count as usize];
    ids.into_iter()
        .filter(|id| online.contains(id))
        .map(bounds_of)
        .collect()
}

pub fn create(width: u32, height: u32, name: &str) -> Result<DisplayInfo, String> {
    validate_size(width, height)?;
    let _guard = parking::lock();
    let mut guard = DISPLAYS.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    if map.len() >= MAX_DISPLAYS {
        return Err(format!("at most {MAX_DISPLAYS} virtual displays"));
    }
    let serial = NEXT_SERIAL.fetch_add(1, Ordering::Relaxed);
    let handle = unsafe { build(width, height, name, serial)? };
    let display_id: u32 = unsafe { msg_send![&*handle.0, displayID] };
    if display_id == 0 {
        return Err("CGVirtualDisplay returned display id 0".into());
    }
    map.insert(display_id, handle);
    Ok(bounds_of(display_id))
}

pub fn remove(display_id: u32) -> Result<(), String> {
    let mut journal = parking::lock();
    if !owns(display_id) {
        return Err(format!(
            "display {display_id} was not created by this driver"
        ));
    }
    journal.restore(Some(display_id));
    if let Some(map) = DISPLAYS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        map.remove(&display_id);
    }
    Ok(())
}

fn owns(id: u32) -> bool {
    DISPLAYS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|m| m.contains_key(&id))
}

/// Lives inside the daemon socket's exclusive lifetime.
#[must_use]
pub struct DisplayLifetime(());

pub fn start_daemon(path: std::path::PathBuf) -> DisplayLifetime {
    parking::recover(path);
    DisplayLifetime(())
}

impl Drop for DisplayLifetime {
    fn drop(&mut self) {
        let mut journal = parking::lock();
        let ids: Vec<_> = DISPLAYS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .flat_map(|map| map.keys().copied())
            .collect();
        for id in ids {
            journal.restore(Some(id));
        }
        *DISPLAYS.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *journal = Default::default();
    }
}

// CGVirtualDisplay* are private CoreGraphics classes. Check every class and
// selector before messaging them, so a macOS release that renames or drops one
// returns an error instead of raising an Objective-C exception.
fn class(name: &str, selectors: &[Sel]) -> Result<&'static AnyClass, String> {
    let class = AnyClass::get(name)
        .ok_or_else(|| format!("{name} is not available on this macOS build"))?;
    match selectors.iter().find(|sel| !class.responds_to(**sel)) {
        Some(missing) => Err(format!(
            "{name} does not respond to {} on this macOS build",
            missing.name()
        )),
        None => Ok(class),
    }
}

struct Classes {
    descriptor: &'static AnyClass,
    settings: &'static AnyClass,
    mode: &'static AnyClass,
    display: &'static AnyClass,
}

fn classes() -> Result<Classes, String> {
    Ok(Classes {
        descriptor: class(
            "CGVirtualDisplayDescriptor",
            &[
                sel!(setName:),
                sel!(setMaxPixelsWide:),
                sel!(setMaxPixelsHigh:),
                sel!(setSizeInMillimeters:),
                sel!(setWhitePoint:),
                sel!(setBluePrimary:),
                sel!(setGreenPrimary:),
                sel!(setRedPrimary:),
                sel!(setVendorID:),
                sel!(setProductID:),
                sel!(setSerialNum:),
                sel!(setQueue:),
            ],
        )?,
        settings: class(
            "CGVirtualDisplaySettings",
            &[sel!(setHiDPI:), sel!(setModes:)],
        )?,
        mode: class(
            "CGVirtualDisplayMode",
            &[sel!(initWithWidth:height:refreshRate:)],
        )?,
        display: class(
            "CGVirtualDisplay",
            &[
                sel!(initWithDescriptor:),
                sel!(applySettings:),
                sel!(displayID),
            ],
        )?,
    })
}

unsafe fn build(width: u32, height: u32, name: &str, serial: u32) -> Result<Handle, String> {
    let Classes {
        descriptor: descriptor_class,
        settings: settings_class,
        mode: mode_class,
        display: display_class,
    } = classes()?;

    let descriptor: Retained<AnyObject> = msg_send_id![descriptor_class, new];
    let ns_name = NSString::from_str(name);
    let queue = dispatch_get_global_queue(GLOBAL_QUEUE_PRIORITY_HIGH, 0) as *mut AnyObject;
    let size_mm = NSSize::new(
        25.4 * f64::from(width) / PIXELS_PER_INCH,
        25.4 * f64::from(height) / PIXELS_PER_INCH,
    );
    let _: () = msg_send![&*descriptor, setName: &*ns_name];
    let _: () = msg_send![&*descriptor, setMaxPixelsWide: width];
    let _: () = msg_send![&*descriptor, setMaxPixelsHigh: height];
    let _: () = msg_send![&*descriptor, setSizeInMillimeters: size_mm];
    let _: () = msg_send![&*descriptor, setWhitePoint: NSPoint::new(0.3125, 0.3291)];
    let _: () = msg_send![&*descriptor, setBluePrimary: NSPoint::new(0.1494, 0.0557)];
    let _: () = msg_send![&*descriptor, setGreenPrimary: NSPoint::new(0.2559, 0.6983)];
    let _: () = msg_send![&*descriptor, setRedPrimary: NSPoint::new(0.6797, 0.3203)];
    let _: () = msg_send![&*descriptor, setVendorID: VENDOR_ID];
    let _: () = msg_send![&*descriptor, setProductID: PRODUCT_ID];
    let _: () = msg_send![&*descriptor, setSerialNum: serial];
    let _: () = msg_send![&*descriptor, setQueue: queue];

    let display: Option<Retained<AnyObject>> =
        msg_send_id![msg_send_id![display_class, alloc], initWithDescriptor: &*descriptor];
    let display = display.ok_or("CGVirtualDisplay initWithDescriptor failed")?;

    let settings: Retained<AnyObject> = msg_send_id![settings_class, new];
    let hidpi: u32 = 0;
    let _: () = msg_send![&*settings, setHiDPI: hidpi];
    let mode: Retained<AnyObject> = msg_send_id![
        msg_send_id![mode_class, alloc],
        initWithWidth: width,
        height: height,
        refreshRate: REFRESH_HZ
    ];
    let modes = NSArray::from_vec(vec![mode]);
    let _: () = msg_send![&*settings, setModes: &*modes];
    let applied: bool = msg_send![&*display, applySettings: &*settings];
    if !applied {
        return Err("CGVirtualDisplay applySettings failed".into());
    }
    Ok(Handle(display))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_limits_reject_out_of_range_edges() {
        assert!(validate_size(1920, 1080).is_ok());
        assert!(validate_size(639, 1080).is_err());
        assert!(validate_size(1920, 7681).is_err());
    }

    #[test]
    fn a_missing_private_class_or_selector_is_an_error() {
        assert!(class("CGVirtualDisplayNoSuchClass", &[]).is_err());
        let err = class("NSObject", &[sel!(applySettings:)]).unwrap_err();
        assert!(err.contains("applySettings:"), "{err}");
        assert!(class("NSObject", &[sel!(description)]).is_ok());
    }

    #[test]
    fn this_macos_has_every_private_class_and_selector_the_guard_checks() {
        if let Err(err) = classes() {
            panic!("{err}");
        }
    }

    #[test]
    fn removing_an_unknown_display_is_an_error() {
        assert!(remove(4_000_000_000).is_err());
    }
}

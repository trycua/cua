// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::tools::set_window_frame::parking;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

use core_graphics::display::{CGConfigureOption, CGDisplay, CGDisplayBounds, CGDisplayMode};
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
    // Capture before creation: WindowServer may immediately mirror the new
    // display and change the physical screen's mode and origin (#9185).
    let layout = SavedLayout::capture()?;
    let serial = NEXT_SERIAL.fetch_add(1, Ordering::Relaxed);
    let create_extended = || -> Result<_, String> {
        let handle = unsafe { build(width, height, name, serial)? };
        let id: u32 = unsafe { msg_send![&*handle.0, displayID] };
        if id == 0 {
            return Err("CGVirtualDisplay returned display id 0".into());
        }
        let info = layout.extend(id)?;
        Ok((handle, info))
    };
    // The failed handle must drop before WindowServer restores the saved layout.
    let (handle, info) = create_extended().map_err(|error| match layout.restore() {
        Ok(()) => error,
        Err(restore) => format!("{error}; restoring display layout failed: {restore}"),
    })?;
    map.insert(info.display_id, handle);
    Ok(info)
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

// Keep the user's existing mirror sets, display modes and positions. Only the
// newly created display is forced into an extended layout.
struct SavedDisplay {
    info: DisplayInfo,
    mirror_of: u32,
    mode: Option<CGDisplayMode>,
}

struct SavedLayout {
    main: u32,
    displays: Vec<SavedDisplay>,
}

impl SavedLayout {
    fn capture() -> Result<Self, String> {
        let mut ids = [0; 32];
        let mut count = 0;
        let status = unsafe { CGGetOnlineDisplayList(32, ids.as_mut_ptr(), &mut count) };
        if status != 0 || count == 0 || count as usize >= ids.len() {
            return Err(format!("cannot capture existing display layout: {status}"));
        }
        let displays = ids[..count as usize]
            .iter()
            .map(|&id| {
                let display = CGDisplay::new(id);
                SavedDisplay {
                    info: bounds_of(id),
                    mirror_of: display.mirrors_display(),
                    // CGVirtualDisplay may have bounds but no public display
                    // mode. Preserve that display without trying to reset it.
                    mode: display.display_mode(),
                }
            })
            .collect();
        Ok(Self {
            main: CGDisplay::main().id,
            displays,
        })
    }

    fn check_saved_displays(&self) -> Result<(), String> {
        if CGDisplay::main().id != self.main {
            return Err("macOS changed the primary display".into());
        }
        for saved in &self.displays {
            let id = saved.info.display_id;
            let screen = CGDisplay::new(id);
            if bounds_of(id) != saved.info
                || screen.mirrors_display() != saved.mirror_of
                || saved.mode.as_ref().is_some_and(|mode| {
                    screen.display_mode().as_ref().map(mode_key) != Some(mode_key(mode))
                })
            {
                return Err(format!("macOS changed the layout or mode of display {id}"));
            }
        }
        Ok(())
    }

    fn restore(&self) -> Result<(), String> {
        if self.check_saved_displays().is_err() {
            self.apply(None)?;
            self.check_saved_displays()?;
        }
        Ok(())
    }

    fn extend(&self, id: u32) -> Result<DisplayInfo, String> {
        wait_for_online(id)?;
        self.apply(Some(id))?;
        self.check_saved_displays()?;
        let actual = bounds_of(id);
        let (x, y) = extension_origin(self.displays.iter().map(|s| &s.info));
        if !CGDisplay::new(id).is_online()
            || CGDisplay::new(id).is_in_mirror_set()
            || actual.width <= 0.0
            || actual.height <= 0.0
            || actual.x != f64::from(x)
            || actual.y != f64::from(y)
            || self.displays.iter().any(|s| overlaps(&actual, &s.info))
        {
            return Err("macOS did not preserve an extended agent display layout".into());
        }
        Ok(actual)
    }

    fn apply(&self, new_id: Option<u32>) -> Result<(), String> {
        let display = CGDisplay::new(self.main);
        let config = display
            .begin_configuration()
            .map_err(|e| format!("begin display configuration failed: {e}"))?;
        let configure = || -> Result<(), String> {
            if let Some(id) = new_id {
                if CGDisplay::new(id).is_in_mirror_set() {
                    CGDisplay::new(id)
                        .configure_display_mirror_of_display(&config, &CGDisplay::new(0))
                        .map_err(|e| format!("unmirror display {id}: {e}"))?;
                }
            }
            for saved in &self.displays {
                let id = saved.info.display_id;
                let screen = CGDisplay::new(id);
                // Reapplying 'no mirror' to a mirror-set master would dissolve
                // an intentional set. Restore only relationships changed by creation.
                if screen.mirrors_display() != saved.mirror_of {
                    screen
                        .configure_display_mirror_of_display(
                            &config,
                            &CGDisplay::new(saved.mirror_of),
                        )
                        .map_err(|e| format!("restore display {id} mirroring: {e}"))?;
                }
                if saved.mirror_of == 0 {
                    if let Some(mode) = &saved.mode {
                        if !screen
                            .display_mode()
                            .is_some_and(|current| mode_key(&current) == mode_key(mode))
                        {
                            screen
                                .configure_display_with_display_mode(&config, mode)
                                .map_err(|e| format!("restore display {id} mode: {e}"))?;
                        }
                    }
                    let current = screen.bounds();
                    if current.origin.x != saved.info.x
                        || current.origin.y != saved.info.y
                        || (id == self.main && CGDisplay::main().id != self.main)
                    {
                        screen
                            .configure_display_origin(
                                &config,
                                saved.info.x as i32,
                                saved.info.y as i32,
                            )
                            .map_err(|e| format!("restore display {id} origin: {e}"))?;
                    }
                }
            }
            if let Some(id) = new_id {
                let (x, y) = extension_origin(self.displays.iter().map(|s| &s.info));
                CGDisplay::new(id)
                    .configure_display_origin(&config, x, y)
                    .map_err(|e| format!("place agent display {id}: {e}"))?;
            }
            Ok(())
        };
        if let Err(error) = configure() {
            let _ = display.cancel_configuration(&config);
            return Err(format!("configure extended display failed: {error}"));
        }
        // Session-scoped, never write the user's permanent display preferences.
        display
            .complete_configuration(&config, CGConfigureOption::ConfigureForSession)
            .map_err(|e| format!("complete display configuration failed: {e}"))
    }
}

fn mode_key(mode: &CGDisplayMode) -> (u64, u64, u64, u64, f64, u32) {
    (
        mode.width(),
        mode.height(),
        mode.pixel_width(),
        mode.pixel_height(),
        mode.refresh_rate(),
        mode.io_flags(),
    )
}

fn wait_for_online(id: u32) -> Result<(), String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !CGDisplay::new(id).is_online()
        || bounds_of(id).width <= 0.0
        || bounds_of(id).height <= 0.0
    {
        if std::time::Instant::now() >= deadline {
            return Err(format!("agent display {id} did not come online"));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    Ok(())
}

fn extension_origin<'a>(displays: impl Iterator<Item = &'a DisplayInfo>) -> (i32, i32) {
    // Abut the rightmost screen at its top edge (which may be above/below
    // the primary display). This avoids both overlaps and disconnected gaps.
    let rightmost = displays
        .max_by(|a, b| (a.x + a.width).total_cmp(&(b.x + b.width)))
        .expect("a captured layout has at least one display");
    ((rightmost.x + rightmost.width) as i32, rightmost.y as i32)
}

fn overlaps(a: &DisplayInfo, b: &DisplayInfo) -> bool {
    a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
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

    fn screen(id: u32, x: f64, y: f64, width: f64, height: f64) -> DisplayInfo {
        DisplayInfo {
            display_id: id,
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn extension_abuts_the_rightmost_display_without_overlapping_existing_screens() {
        let cases = [
            vec![screen(1, 0.0, 0.0, 1728.0, 1117.0)],
            vec![
                screen(1, 0.0, 0.0, 1728.0, 1117.0),
                screen(2, -1920.0, -200.0, 1920.0, 1080.0),
            ],
            vec![
                screen(1, 0.0, 0.0, 1728.0, 1117.0),
                screen(2, 1728.0, -1200.0, 1920.0, 1200.0),
            ],
            vec![
                screen(1, 0.0, 0.0, 1728.0, 1117.0),
                screen(2, 0.0, 0.0, 1728.0, 1117.0),
            ],
        ];
        for displays in cases {
            let (x, y) = extension_origin(displays.iter());
            let new = screen(99, x.into(), y.into(), 1440.0, 1000.0);
            assert_ne!((x, y), (0, 0), "must not replace the primary display");
            assert!(displays.iter().all(|old| !overlaps(old, &new)));
            assert!(
                displays
                    .iter()
                    .any(|old| { new.x == old.x + old.width && new.y == old.y }),
                "must touch an existing display, including vertically offset layouts"
            );
        }
    }

    // These tests intentionally reconfigure the live display server. Run only
    // on a disposable macOS desktop, serially, with --ignored native_layout.
    struct RestoreLayout {
        layout: SavedLayout,
        owned: Vec<u32>,
    }

    fn remove_fixture_display(id: u32) {
        remove(id).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while CGDisplay::new(id).is_online() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    impl Drop for RestoreLayout {
        fn drop(&mut self) {
            for id in self.owned.drain(..).rev() {
                remove_fixture_display(id);
            }
            if let Err(error) = self.layout.restore() {
                eprintln!("native display fixture cleanup: {error}");
            }
        }
    }

    #[test]
    #[ignore = "reconfigures a live macOS desktop; run serially on a disposable desktop"]
    fn native_layout_repairs_an_unwanted_mirror_set() {
        let mut restore = RestoreLayout {
            layout: SavedLayout::capture().unwrap(),
            owned: Vec::new(),
        };
        let info = create(1440, 1000, "Cua layout regression").unwrap();
        let id = info.display_id;
        restore.owned.push(id);
        let primary = CGDisplay::new(restore.layout.main);
        let config = primary.begin_configuration().unwrap();
        // In #9185 the virtual display is the master and the built-in panel follows it.
        let agent = CGDisplay::new(id);
        let setup = agent
            .configure_display_origin(&config, 0, 0)
            .and_then(|()| primary.configure_display_mirror_of_display(&config, &agent));
        if let Err(error) = setup {
            let _ = primary.cancel_configuration(&config);
            panic!("fixture mirror setup failed: {error}");
        }
        if let Err(error) =
            primary.complete_configuration(&config, CGConfigureOption::ConfigureForSession)
        {
            panic!("fixture mirror commit failed: {error}");
        }
        assert_eq!(primary.mirrors_display(), id);
        assert_eq!(CGDisplay::main().id, id);
        restore.layout.extend(id).unwrap();
        assert!(!CGDisplay::new(id).is_in_mirror_set());
        assert_eq!(CGDisplay::main().id, restore.layout.main);
        for saved in &restore.layout.displays {
            assert_eq!(bounds_of(saved.info.display_id), saved.info);
            if let Some(mode) = &saved.mode {
                let current = CGDisplay::new(saved.info.display_id)
                    .display_mode()
                    .unwrap();
                assert_eq!(mode_key(&current), mode_key(mode));
            }
        }
    }

    #[test]
    #[ignore = "creates live macOS displays; run serially on a disposable desktop"]
    fn native_layout_multiple_displays_preserve_the_primary_and_cleanup() {
        let mut restore = RestoreLayout {
            layout: SavedLayout::capture().unwrap(),
            owned: Vec::new(),
        };
        let error = restore.layout.apply(Some(u32::MAX)).unwrap_err();
        assert!(
            error.starts_with("configure extended display failed:"),
            "{error}"
        );
        // A failed configuration must be cancelled so the next real create works.
        for (width, height) in [(1440, 1000), (1600, 1000)] {
            let info = create(width, height, "Cua layout regression").unwrap();
            restore.owned.push(info.display_id);
            assert_eq!(CGDisplay::main().id, restore.layout.main);
            assert!(!CGDisplay::new(info.display_id).is_in_mirror_set());
            assert!(restore
                .layout
                .displays
                .iter()
                .all(|s| !overlaps(&s.info, &info)));
        }
        let screens = list();
        let a = screens
            .iter()
            .find(|s| s.display_id == restore.owned[0])
            .unwrap();
        let b = screens
            .iter()
            .find(|s| s.display_id == restore.owned[1])
            .unwrap();
        assert!(!overlaps(a, b));
        for id in restore.owned.drain(..).rev() {
            remove_fixture_display(id);
        }
        for saved in &restore.layout.displays {
            assert_eq!(bounds_of(saved.info.display_id), saved.info);
        }
    }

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

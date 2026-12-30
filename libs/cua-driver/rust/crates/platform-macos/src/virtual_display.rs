// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::events::AxWait;
use crate::os::frame::parking;
use cua_driver_core::os::DisplayInfo;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{LazyLock, Mutex, MutexGuard};

use core_graphics::display::{
    CGBeginDisplayConfiguration, CGCancelDisplayConfiguration, CGCompleteDisplayConfiguration,
    CGConfigureOption, CGDisplay, CGDisplayBounds, CGDisplayConfigRef, CGDisplayMode, CGError,
};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Sel};
use objc2::{msg_send, msg_send_id, sel};
use objc2_foundation::{NSArray, NSPoint, NSSize, NSString};

const MAX_DISPLAYS: usize = 8;
const FIRST_SERIAL: u32 = 0x6001;
const MIN_EDGE: u32 = 640;
const MAX_EDGE: u32 = 7680;
const PIXELS_PER_INCH: f64 = 110.0;
const REFRESH_HZ: f64 = 60.0;
const VENDOR_ID: u32 = 0x0505;
const PRODUCT_ID: u32 = 0x5678;
const GLOBAL_QUEUE_PRIORITY_HIGH: isize = 2;
const DISPLAY_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
// First registration can take longer than a mode change or teardown.
const DISPLAY_ONLINE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

extern "C" {
    fn CGGetOnlineDisplayList(max_displays: u32, displays: *mut u32, count: *mut u32) -> i32;
    fn dispatch_get_global_queue(identifier: isize, flags: usize) -> *mut c_void;
}

struct Handle(Retained<AnyObject>);

unsafe impl Send for Handle {}

#[derive(Default)]
struct Displays {
    live: HashMap<u32, (u32, Handle)>,
}

static DISPLAYS: LazyLock<Mutex<Displays>> = LazyLock::new(Default::default);

fn displays() -> MutexGuard<'static, Displays> {
    DISPLAYS.lock().unwrap_or_else(|e| e.into_inner())
}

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
    !displays().live.is_empty()
}

pub fn list() -> Vec<DisplayInfo> {
    let displays = displays();
    let mut ids: Vec<u32> = displays.live.keys().copied().collect();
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

// ColorSync retains profiles after a virtual display disappears. Bound the
// identities we create, and skip displays that are still online during teardown.
fn free_serial(is_used: impl Fn(u32) -> bool) -> Option<u32> {
    (FIRST_SERIAL..FIRST_SERIAL + MAX_DISPLAYS as u32).find(|&serial| !is_used(serial))
}

// CGDisplayIsOnline can return -1 for removed IDs, which is truthy in
// core-graphics. Check the online list for both registration and teardown.
fn online_display_ids() -> Result<Vec<u32>, String> {
    let mut count = 0;
    let status = unsafe { CGGetOnlineDisplayList(0, std::ptr::null_mut(), &mut count) };
    if status != 0 {
        return Err(format!("could not count online displays ({status})"));
    }
    // Ask for one extra slot so a display arriving during enumeration cannot
    // silently truncate the list used to check identity collisions.
    let capacity = count.saturating_add(1);
    let mut ids = vec![0; capacity as usize];
    let status = unsafe { CGGetOnlineDisplayList(capacity, ids.as_mut_ptr(), &mut count) };
    if status != 0 || count >= capacity {
        return Err(format!(
            "could not enumerate a stable display list ({status})"
        ));
    }
    ids.truncate(count as usize);
    Ok(ids)
}

fn online_display_serials() -> Result<Vec<u32>, String> {
    Ok(online_display_ids()?
        .into_iter()
        .map(CGDisplay::new)
        .filter(|d| d.vendor_number() == VENDOR_ID && d.model_number() == PRODUCT_ID)
        .map(|d| d.serial_number())
        .collect())
}

pub fn create(width: u32, height: u32, name: &str) -> Result<DisplayInfo, String> {
    create_with_layout(width, height, name, SavedLayout::extend)
}

// A visibility fixture can use either side of the primary. Moving an already
// extended display in libtest (which has no AppKit event loop) can leave
// CoreGraphics reporting the old layout after the display has been removed.
#[cfg(test)]
pub(crate) fn create_fixture(width: u32, height: u32, name: &str) -> Result<DisplayInfo, String> {
    create_with_layout(width, height, name, |layout, id| {
        layout.check_extended(id).or_else(|_| layout.extend(id))
    })
}

fn create_with_layout(
    width: u32,
    height: u32,
    name: &str,
    place: impl FnOnce(&SavedLayout, u32) -> Result<DisplayInfo, String>,
) -> Result<DisplayInfo, String> {
    validate_size(width, height)?;
    let _guard = parking::lock();
    let mut displays = displays();
    if displays.live.len() >= MAX_DISPLAYS {
        return Err(format!("at most {MAX_DISPLAYS} virtual displays"));
    }
    // Capture before creation: WindowServer may immediately mirror the new
    // display and change the physical screen's mode and origin (#9185).
    let layout = SavedLayout::capture()?;
    let online_serials = online_display_serials()?;
    let serial = free_serial(|serial| {
        online_serials.contains(&serial) || displays.live.values().any(|(used, _)| *used == serial)
    })
    .ok_or("no virtual display identity is available; retry after teardown")?;
    let mut restore_error = None;
    let created = (|| -> Result<_, String> {
        // Declared before `handle` so `handle` always drops first on error or
        // unwind, letting the virtual display finish tearing down before restore.
        let mut rollback = CreateRollbackGuard::new(&layout, &mut restore_error);
        let handle = unsafe { build(width, height, name, serial)? };
        let id: u32 = unsafe { msg_send![&*handle.0, displayID] };
        if id == 0 {
            return Err("CGVirtualDisplay returned display id 0".into());
        }
        rollback.set_display_id(id);
        wait_for_online(id)?;
        ensure_size(&handle, id, width, height)?;
        let info = place(&layout, id)?;
        if !has_size(&info, width, height) {
            return Err(format!(
                "macOS set agent display {id} to {}x{} instead of {width}x{height}",
                info.width, info.height
            ));
        }
        rollback.disarm();
        Ok((handle, info))
    })();
    let (handle, info) = match created {
        Ok(pair) => pair,
        Err(error) => {
            return Err(match restore_error {
                Some(restore) => format!("{error}; restoring display layout failed: {restore}"),
                None => error,
            });
        }
    };
    displays.live.insert(info.display_id, (serial, handle));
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
    displays().live.remove(&display_id);
    Ok(())
}

fn owns(id: u32) -> bool {
    displays().live.contains_key(&id)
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
        let ids: Vec<_> = displays().live.keys().copied().collect();
        for id in ids {
            journal.restore(Some(id));
        }
        displays().live.clear();
        *journal = Default::default();
    }
}

// RAII wrapper for a CoreGraphics display configuration transaction.
struct DisplayConfigGuard(Option<CGDisplayConfigRef>);

impl DisplayConfigGuard {
    fn begin() -> Result<Self, CGError> {
        let mut config: CGDisplayConfigRef = std::ptr::null_mut();
        let status = unsafe { CGBeginDisplayConfiguration(&mut config) };
        if status == 0 {
            Ok(Self(Some(config)))
        } else {
            Err(status)
        }
    }

    fn raw(&self) -> &CGDisplayConfigRef {
        self.0
            .as_ref()
            .expect("display configuration ref is held until completion or drop")
    }

    fn complete(mut self, option: CGConfigureOption) -> Result<(), CGError> {
        let config = self
            .0
            .take()
            .expect("display configuration ref is held until completion or drop");
        // CGCompleteDisplayConfiguration consumes the ref even when it returns
        // an error, so taking it first ensures Drop never cancels it afterward.
        let status = unsafe { CGCompleteDisplayConfiguration(config, option) };
        if status == 0 {
            Ok(())
        } else {
            Err(status)
        }
    }
}

impl Drop for DisplayConfigGuard {
    fn drop(&mut self) {
        if let Some(config) = self.0.take() {
            unsafe {
                let _ = CGCancelDisplayConfiguration(config);
            }
        }
    }
}

struct CreateRollbackGuard<'a> {
    layout: &'a SavedLayout,
    display_id: Option<u32>,
    armed: bool,
    restore_error: &'a mut Option<String>,
}

impl<'a> CreateRollbackGuard<'a> {
    fn new(layout: &'a SavedLayout, restore_error: &'a mut Option<String>) -> Self {
        Self {
            layout,
            display_id: None,
            armed: true,
            restore_error,
        }
    }

    fn set_display_id(&mut self, id: u32) {
        self.display_id = Some(id);
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CreateRollbackGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(id) = self.display_id {
            if !wait_for_offline(id) {
                tracing::warn!(
                    display_id = id,
                    "virtual display stayed online past teardown timeout; restoring layout anyway"
                );
            }
        }
        if let Err(error) = self.layout.restore() {
            if std::thread::panicking() {
                tracing::warn!("restoring display layout during unwind failed: {error}");
            }
            *self.restore_error = Some(error);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfigOp {
    UnmirrorNew(u32),
    Unmirror(u32),
    RestoreMode(u32),
    SetOrigin { id: u32, x: i32, y: i32 },
    SetMirror { id: u32, master: u32 },
    PlaceNew { id: u32, x: i32, y: i32 },
}

#[derive(Clone, Copy, Debug)]
struct NewDisplayState {
    id: u32,
    in_mirror_set: bool,
}

#[derive(Clone, Copy, Debug)]
struct DisplayPlanInput<'a> {
    saved_info: &'a DisplayInfo,
    saved_mirror_of: u32,
    current_x: f64,
    current_y: f64,
    current_mirror_of: u32,
    mode_matches: bool,
}

fn plan_apply(
    saved_main: u32,
    current_main: u32,
    displays: &[DisplayPlanInput<'_>],
    new_display: Option<NewDisplayState>,
) -> Vec<ConfigOp> {
    let mut ops = Vec::new();

    // Pass 1: unmirror the new display (if in a mirror set), then unmirror and
    // restore modes for all independent (non-slave) saved displays.
    if let Some(new) = new_display {
        if new.in_mirror_set {
            ops.push(ConfigOp::UnmirrorNew(new.id));
        }
    }
    for d in displays.iter().filter(|d| d.saved_mirror_of == 0) {
        // Reapplying 'no mirror' to a mirror-set master would dissolve an
        // intentional set. Unmirror only displays that were turned into slaves.
        if d.current_mirror_of != 0 {
            ops.push(ConfigOp::Unmirror(d.saved_info.display_id));
        }
    }
    for d in displays.iter().filter(|d| d.saved_mirror_of == 0) {
        if !d.mode_matches {
            ops.push(ConfigOp::RestoreMode(d.saved_info.display_id));
        }
    }

    // Pass 2: configure origins for independent displays. Changing the main
    // display makes CoreGraphics auto-translate all other displays, so set
    // `saved_main` first and then rewrite every sibling origin.
    if current_main != saved_main {
        if let Some(main) = displays
            .iter()
            .find(|d| d.saved_info.display_id == saved_main && d.saved_mirror_of == 0)
        {
            ops.push(ConfigOp::SetOrigin {
                id: main.saved_info.display_id,
                x: round_coord(main.saved_info.x),
                y: round_coord(main.saved_info.y),
            });
        }
        for d in displays
            .iter()
            .filter(|d| d.saved_mirror_of == 0 && d.saved_info.display_id != saved_main)
        {
            ops.push(ConfigOp::SetOrigin {
                id: d.saved_info.display_id,
                x: round_coord(d.saved_info.x),
                y: round_coord(d.saved_info.y),
            });
        }
    } else {
        for d in displays.iter().filter(|d| d.saved_mirror_of == 0) {
            if d.current_x != d.saved_info.x || d.current_y != d.saved_info.y {
                ops.push(ConfigOp::SetOrigin {
                    id: d.saved_info.display_id,
                    x: round_coord(d.saved_info.x),
                    y: round_coord(d.saved_info.y),
                });
            }
        }
    }

    // Pass 3: re-attach mirror slaves whose master changed after their masters
    // have been unmirrored, mode-restored, and positioned.
    for d in displays.iter().filter(|d| d.saved_mirror_of != 0) {
        if d.current_mirror_of != d.saved_mirror_of {
            ops.push(ConfigOp::SetMirror {
                id: d.saved_info.display_id,
                master: d.saved_mirror_of,
            });
        }
    }

    if let Some(new) = new_display {
        let (x, y) = extension_origin(displays.iter().map(|d| d.saved_info));
        ops.push(ConfigOp::PlaceNew { id: new.id, x, y });
    }

    ops
}

fn validate_captured_main(main: u32, online_ids: &[u32]) -> Result<(), String> {
    if main == 0 {
        return Err("cannot capture existing display layout: primary display id is 0".into());
    }
    if !online_ids.contains(&main) {
        return Err(format!(
            "cannot capture existing display layout: primary display {main} is not online"
        ));
    }
    Ok(())
}

fn saved_display_matches(
    saved_info: &DisplayInfo,
    saved_mirror_of: u32,
    current_mirror_of: u32,
    current_info: Option<&DisplayInfo>,
    mode_matches: bool,
) -> bool {
    if saved_mirror_of != 0 {
        current_mirror_of == saved_mirror_of
    } else {
        current_mirror_of == 0 && current_info == Some(saved_info) && mode_matches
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
        let online = &ids[..count as usize];
        let main = CGDisplay::main().id;
        validate_captured_main(main, online)?;
        let displays = online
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
        Ok(Self { main, displays })
    }

    fn check_saved_displays(&self) -> Result<(), String> {
        if CGDisplay::main().id != self.main {
            return Err("macOS changed the primary display".into());
        }
        for saved in &self.displays {
            let id = saved.info.display_id;
            let screen = CGDisplay::new(id);
            let current_mirror_of = screen.mirrors_display();
            let (current_info, mode_matches) = if saved.mirror_of == 0 {
                (
                    Some(bounds_of(id)),
                    saved_mode_matches(saved.mode.as_ref(), screen.display_mode().as_ref()),
                )
            } else {
                (None, true)
            };
            if !saved_display_matches(
                &saved.info,
                saved.mirror_of,
                current_mirror_of,
                current_info.as_ref(),
                mode_matches,
            ) {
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
        self.apply(Some(id))?;
        let actual = self.check_extended(id)?;
        let (x, y) = extension_origin(self.displays.iter().map(|s| &s.info));
        if actual.x != f64::from(x) || actual.y != f64::from(y) {
            return Err("macOS did not preserve an extended agent display layout".into());
        }
        Ok(actual)
    }

    fn check_extended(&self, id: u32) -> Result<DisplayInfo, String> {
        self.check_saved_displays()?;
        let actual = bounds_of(id);
        if !online_display_ids()?.contains(&id)
            || CGDisplay::new(id).is_in_mirror_set()
            || actual.width <= 0.0
            || actual.height <= 0.0
            || self.displays.iter().any(|s| overlaps(&actual, &s.info))
        {
            return Err("macOS did not preserve an extended agent display layout".into());
        }
        Ok(actual)
    }

    fn apply(&self, new_id: Option<u32>) -> Result<(), String> {
        let config = DisplayConfigGuard::begin()
            .map_err(|e| format!("begin display configuration failed: {e}"))?;
        let current_main = CGDisplay::main().id;
        let new_display = new_id.map(|id| NewDisplayState {
            id,
            in_mirror_set: CGDisplay::new(id).is_in_mirror_set(),
        });
        let inputs: Vec<_> = self
            .displays
            .iter()
            .map(|saved| {
                let screen = CGDisplay::new(saved.info.display_id);
                let current_mirror_of = screen.mirrors_display();
                let (current_x, current_y, mode_matches) = if saved.mirror_of == 0 {
                    let current = screen.bounds();
                    let mode_matches =
                        saved_mode_matches(saved.mode.as_ref(), screen.display_mode().as_ref());
                    (current.origin.x, current.origin.y, mode_matches)
                } else {
                    (saved.info.x, saved.info.y, true)
                };
                DisplayPlanInput {
                    saved_info: &saved.info,
                    saved_mirror_of: saved.mirror_of,
                    current_x,
                    current_y,
                    current_mirror_of,
                    mode_matches,
                }
            })
            .collect();
        let ops = plan_apply(self.main, current_main, &inputs, new_display);
        if let Err(error) = self.execute_ops(config.raw(), &ops) {
            drop(config);
            return Err(format!("configure extended display failed: {error}"));
        }
        // Session-scoped, never write the user's permanent display preferences.
        config
            .complete(CGConfigureOption::ConfigureForSession)
            .map_err(|e| format!("complete display configuration failed: {e}"))
    }

    fn execute_ops(&self, config: &CGDisplayConfigRef, ops: &[ConfigOp]) -> Result<(), String> {
        for &op in ops {
            match op {
                ConfigOp::UnmirrorNew(id) => CGDisplay::new(id)
                    .configure_display_mirror_of_display(config, &CGDisplay::new(0))
                    .map_err(|e| format!("unmirror display {id}: {e}"))?,
                ConfigOp::Unmirror(id) => CGDisplay::new(id)
                    .configure_display_mirror_of_display(config, &CGDisplay::new(0))
                    .map_err(|e| format!("restore display {id} mirroring: {e}"))?,
                ConfigOp::RestoreMode(id) => {
                    if let Some(mode) = self
                        .displays
                        .iter()
                        .find(|s| s.info.display_id == id)
                        .and_then(|s| s.mode.as_ref())
                    {
                        CGDisplay::new(id)
                            .configure_display_with_display_mode(config, mode)
                            .map_err(|e| format!("restore display {id} mode: {e}"))?;
                    }
                }
                ConfigOp::SetOrigin { id, x, y } => CGDisplay::new(id)
                    .configure_display_origin(config, x, y)
                    .map_err(|e| format!("restore display {id} origin: {e}"))?,
                ConfigOp::SetMirror { id, master } => CGDisplay::new(id)
                    .configure_display_mirror_of_display(config, &CGDisplay::new(master))
                    .map_err(|e| format!("restore display {id} mirroring: {e}"))?,
                ConfigOp::PlaceNew { id, x, y } => CGDisplay::new(id)
                    .configure_display_origin(config, x, y)
                    .map_err(|e| format!("place agent display {id}: {e}"))?,
            }
        }
        Ok(())
    }
}

fn refresh_rate_key(rate: f64) -> u64 {
    if rate.is_nan() {
        f64::NAN.to_bits()
    } else if rate == 0.0 {
        0.0_f64.to_bits()
    } else {
        rate.to_bits()
    }
}

fn mode_key(mode: &CGDisplayMode) -> (u64, u64, u64, u64, u64, u32) {
    (
        mode.width(),
        mode.height(),
        mode.pixel_width(),
        mode.pixel_height(),
        refresh_rate_key(mode.refresh_rate()),
        mode.io_flags(),
    )
}

fn saved_mode_matches(saved: Option<&CGDisplayMode>, current: Option<&CGDisplayMode>) -> bool {
    saved.is_none_or(|mode| current.map(mode_key) == Some(mode_key(mode)))
}

fn wait_for_online(id: u32) -> Result<(), String> {
    AxWait::for_displays()
        .until(DISPLAY_ONLINE_TIMEOUT, |_| {
            if !online_display_ids().ok()?.contains(&id) {
                return None;
            }
            let bounds = bounds_of(id);
            (bounds.width > 0.0 && bounds.height > 0.0).then_some(())
        })
        .ok_or_else(|| format!("agent display {id} did not come online"))
}

fn has_size(info: &DisplayInfo, width: u32, height: u32) -> bool {
    info.width == f64::from(width) && info.height == f64::from(height)
}

// macOS remembers the mode last used by a serial and restores it over the
// requested one when both fit the new display. Applying the settings again
// once the display is online makes the requested mode stick.
fn ensure_size(handle: &Handle, id: u32, width: u32, height: u32) -> Result<(), String> {
    if has_size(&bounds_of(id), width, height) {
        return Ok(());
    }
    let wait = AxWait::for_displays();
    unsafe { apply_mode(&handle.0, width, height)? };
    wait.until(DISPLAY_WAIT_TIMEOUT, |_| {
        has_size(&bounds_of(id), width, height).then_some(())
    })
    .ok_or_else(|| format!("agent display {id} did not switch to {width}x{height}"))
}

pub(crate) fn wait_for_offline(id: u32) -> bool {
    AxWait::for_displays()
        .until(DISPLAY_WAIT_TIMEOUT, |_| {
            (!online_display_ids().ok()?.contains(&id)).then_some(())
        })
        .is_some()
}

fn round_coord(value: f64) -> i32 {
    value.round() as i32
}

fn extension_origin<'a>(displays: impl Iterator<Item = &'a DisplayInfo>) -> (i32, i32) {
    // Abut the rightmost screen at its top edge (which may be above/below
    // the primary display). This avoids both overlaps and disconnected gaps.
    let rightmost = displays
        .max_by(|a, b| (a.x + a.width).total_cmp(&(b.x + b.width)))
        .expect("a captured layout has at least one display");
    (
        round_coord(rightmost.x + rightmost.width),
        round_coord(rightmost.y),
    )
}

fn overlaps(a: &DisplayInfo, b: &DisplayInfo) -> bool {
    a.width > 0.0
        && a.height > 0.0
        && b.width > 0.0
        && b.height > 0.0
        && a.x < b.x + b.width
        && b.x < a.x + a.width
        && a.y < b.y + b.height
        && b.y < a.y + a.height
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
        display: display_class,
        ..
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
    apply_mode(&display, width, height)?;
    Ok(Handle(display))
}

unsafe fn apply_mode(display: &AnyObject, width: u32, height: u32) -> Result<(), String> {
    let Classes {
        settings: settings_class,
        mode: mode_class,
        ..
    } = classes()?;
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
    let applied: bool = msg_send![display, applySettings: &*settings];
    if !applied {
        return Err("CGVirtualDisplay applySettings failed".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_display_serials_reuse_only_free_slots() {
        assert_eq!(free_serial(|_| false), Some(FIRST_SERIAL));
        assert_eq!(
            free_serial(|serial| serial == FIRST_SERIAL),
            Some(FIRST_SERIAL + 1)
        );
        assert_eq!(
            free_serial(|serial| serial == FIRST_SERIAL + 1),
            Some(FIRST_SERIAL)
        );
        assert_eq!(free_serial(|_| true), None);
    }

    #[test]
    #[ignore = "creates live macOS displays; run serially on a disposable desktop"]
    fn native_layout_reuses_serial_after_teardown() {
        let mut restore = RestoreLayout {
            layout: SavedLayout::capture().unwrap(),
            owned: Vec::new(),
        };
        // Same aspect ratio, so macOS can restore the first size on the second.
        let first = create(1280, 800, "Cua serial reuse regression").unwrap();
        restore.owned.push(first.display_id);
        let serial = CGDisplay::new(first.display_id).serial_number();
        remove(first.display_id).unwrap();
        restore.owned.clear();
        assert!(
            AxWait::for_displays()
                .until(DISPLAY_WAIT_TIMEOUT, |_| {
                    let online = online_display_serials().ok()?;
                    (!online.contains(&serial)).then_some(())
                })
                .is_some(),
            "serial {serial} stayed in the online display list"
        );

        let next = create(1440, 900, "Cua serial reuse regression").unwrap();
        restore.owned.push(next.display_id);
        assert_eq!(CGDisplay::new(next.display_id).serial_number(), serial);
        assert_eq!((next.width, next.height), (1440.0, 900.0));
        assert!(!CGDisplay::new(next.display_id).is_in_mirror_set());

        let current = SavedLayout::capture().unwrap();
        assert_eq!(current.main, restore.layout.main);
        for saved in &restore.layout.displays {
            let actual = current
                .displays
                .iter()
                .find(|d| d.info.display_id == saved.info.display_id)
                .unwrap();
            assert_eq!(actual.info, saved.info);
            assert_eq!(actual.mirror_of, saved.mirror_of);
            assert!(saved_mode_matches(
                saved.mode.as_ref(),
                actual.mode.as_ref()
            ));
        }
    }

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

    #[test]
    fn extension_origin_rounds_fractional_coordinates() {
        let pos = [screen(1, 100.2, 10.6, 200.5, 800.0)];
        assert_eq!(extension_origin(pos.iter()), (301, 11));

        let neg = [screen(1, -1000.4, -200.6, 500.0, 800.0)];
        assert_eq!(extension_origin(neg.iter()), (-500, -201));

        let half = [screen(1, -110.5, 10.5, 100.0, 800.0)];
        assert_eq!(extension_origin(half.iter()), (-11, 11));
    }

    #[test]
    fn overlaps_handles_boundaries_disjoint_and_containment() {
        let base = screen(1, 0.0, 0.0, 1000.0, 800.0);
        // Touching edges and corners are not overlaps.
        assert!(!overlaps(&base, &screen(2, 1000.0, 0.0, 500.0, 800.0)));
        assert!(!overlaps(&base, &screen(2, -500.0, 0.0, 500.0, 800.0)));
        assert!(!overlaps(&base, &screen(2, 0.0, 800.0, 1000.0, 400.0)));
        assert!(!overlaps(&base, &screen(2, 0.0, -400.0, 1000.0, 400.0)));
        assert!(!overlaps(&base, &screen(2, 1000.0, 800.0, 500.0, 400.0)));
        // Separated disjoint regions.
        assert!(!overlaps(&base, &screen(2, 1001.0, 0.0, 500.0, 800.0)));
        assert!(!overlaps(&base, &screen(2, 0.0, 801.0, 1000.0, 400.0)));
        // Zero-area rectangles do not overlap.
        assert!(!overlaps(&base, &screen(2, 500.0, 400.0, 0.0, 100.0)));
        assert!(!overlaps(&base, &screen(2, 500.0, 400.0, 100.0, 0.0)));
        // Partial edge overlaps, containment, and equality.
        assert!(overlaps(&base, &screen(2, 999.0, 0.0, 500.0, 800.0)));
        assert!(overlaps(&base, &screen(2, -499.0, 0.0, 500.0, 800.0)));
        assert!(overlaps(&base, &screen(2, 0.0, 799.0, 1000.0, 400.0)));
        assert!(overlaps(&base, &screen(2, 0.0, -399.0, 1000.0, 400.0)));
        assert!(overlaps(&base, &screen(2, 100.0, 100.0, 200.0, 200.0)));
        assert!(overlaps(&base, &base));
    }

    #[test]
    fn validate_captured_main_rejects_zero_and_offline_primary() {
        let zero = validate_captured_main(0, &[1, 2]).unwrap_err();
        assert!(zero.contains("primary display id is 0"), "{zero}");

        let missing = validate_captured_main(3, &[1, 2]).unwrap_err();
        assert!(
            missing.contains("primary display 3 is not online"),
            "{missing}"
        );

        assert!(validate_captured_main(1, &[]).is_err());
        assert!(validate_captured_main(2, &[1, 2]).is_ok());
    }

    #[test]
    fn refresh_rate_key_normalizes_nan_and_signed_zero() {
        let payload_nan = f64::from_bits(0x7ff8_0000_0000_0042);
        assert_eq!(refresh_rate_key(f64::NAN), refresh_rate_key(payload_nan));
        assert_eq!(refresh_rate_key(f64::NAN), refresh_rate_key(-f64::NAN));
        assert_eq!(refresh_rate_key(0.0), refresh_rate_key(-0.0));
        assert_ne!(refresh_rate_key(f64::NAN), refresh_rate_key(0.0));
        assert_ne!(refresh_rate_key(60.0), refresh_rate_key(59.94));
    }

    #[test]
    fn saved_display_matches_checks_mirror_slaves_by_master_only() {
        let saved = screen(2, 0.0, 0.0, 1728.0, 1117.0);
        let shifted = screen(2, 100.0, 200.0, 1440.0, 900.0);

        // Mirror slaves are validated only by their master relationship.
        assert!(saved_display_matches(&saved, 1, 1, Some(&shifted), false));
        assert!(saved_display_matches(&saved, 1, 1, None, false));
        assert!(!saved_display_matches(&saved, 1, 0, Some(&saved), true));
        assert!(!saved_display_matches(&saved, 1, 3, Some(&saved), true));

        // Independent displays must match mirror state, bounds, and mode.
        assert!(saved_display_matches(&saved, 0, 0, Some(&saved), true));
        assert!(!saved_display_matches(&saved, 0, 1, Some(&saved), true));
        assert!(!saved_display_matches(&saved, 0, 0, Some(&shifted), true));
        assert!(!saved_display_matches(&saved, 0, 0, Some(&saved), false));
        assert!(!saved_display_matches(&saved, 0, 0, None, true));
    }

    #[test]
    fn plan_apply_orders_three_passes_and_rewrites_all_origins_when_main_changes() {
        let main = screen(1, 0.0, 0.0, 1728.0, 1117.0);
        let sibling = screen(2, 1728.0, -0.6, 1920.0, 1080.0);
        let slave = screen(3, 1728.0, -0.6, 1920.0, 1080.0);

        // Deliberately put sibling and its slave before main to verify order independence.
        let inputs = [
            DisplayPlanInput {
                saved_info: &sibling,
                saved_mirror_of: 0,
                current_x: sibling.x,
                current_y: sibling.y,
                current_mirror_of: 0,
                mode_matches: false,
            },
            DisplayPlanInput {
                saved_info: &slave,
                saved_mirror_of: 2,
                current_x: 0.0,
                current_y: 0.0,
                current_mirror_of: 99,
                mode_matches: false,
            },
            DisplayPlanInput {
                saved_info: &main,
                saved_mirror_of: 0,
                current_x: -1728.0,
                current_y: 0.0,
                current_mirror_of: 99,
                mode_matches: false,
            },
        ];

        let ops = plan_apply(
            1,
            99,
            &inputs,
            Some(NewDisplayState {
                id: 99,
                in_mirror_set: true,
            }),
        );
        assert_eq!(
            ops,
            vec![
                ConfigOp::UnmirrorNew(99),
                ConfigOp::Unmirror(1),
                ConfigOp::RestoreMode(2),
                ConfigOp::RestoreMode(1),
                ConfigOp::SetOrigin { id: 1, x: 0, y: 0 },
                ConfigOp::SetOrigin {
                    id: 2,
                    x: 1728,
                    y: -1,
                },
                ConfigOp::SetMirror { id: 3, master: 2 },
                ConfigOp::PlaceNew {
                    id: 99,
                    x: 3648,
                    y: -1,
                },
            ]
        );
    }

    #[test]
    fn plan_apply_skips_unchanged_origins_and_slaves_when_main_unchanged() {
        let main = screen(1, 0.0, 0.0, 1728.0, 1117.0);
        let stable = screen(2, 1728.0, 0.0, 1920.0, 1080.0);
        let moved = screen(3, -1920.0, 100.0, 1920.0, 1080.0);
        let slave = screen(4, 1728.0, 0.0, 1920.0, 1080.0);

        let inputs = [
            DisplayPlanInput {
                saved_info: &main,
                saved_mirror_of: 0,
                current_x: 0.0,
                current_y: 0.0,
                current_mirror_of: 0,
                mode_matches: true,
            },
            DisplayPlanInput {
                saved_info: &stable,
                saved_mirror_of: 0,
                current_x: 1728.0,
                current_y: 0.0,
                current_mirror_of: 0,
                mode_matches: true,
            },
            DisplayPlanInput {
                saved_info: &moved,
                saved_mirror_of: 0,
                current_x: -1900.0,
                current_y: 100.0,
                current_mirror_of: 0,
                mode_matches: true,
            },
            DisplayPlanInput {
                saved_info: &slave,
                saved_mirror_of: 2,
                current_x: 0.0,
                current_y: 0.0,
                current_mirror_of: 2,
                mode_matches: false,
            },
        ];

        assert_eq!(
            plan_apply(1, 1, &inputs, None),
            vec![ConfigOp::SetOrigin {
                id: 3,
                x: -1920,
                y: 100,
            }]
        );
    }

    #[test]
    fn plan_apply_only_places_new_display_when_layout_is_clean() {
        let main = screen(1, 0.0, 0.0, 1728.0, 1117.0);
        let slave = screen(2, 0.0, 0.0, 1728.0, 1117.0);
        let inputs = [
            DisplayPlanInput {
                saved_info: &main,
                saved_mirror_of: 0,
                current_x: 0.0,
                current_y: 0.0,
                current_mirror_of: 0,
                mode_matches: true,
            },
            DisplayPlanInput {
                saved_info: &slave,
                saved_mirror_of: 1,
                current_x: 0.0,
                current_y: 0.0,
                current_mirror_of: 1,
                mode_matches: true,
            },
        ];

        assert_eq!(
            plan_apply(
                1,
                1,
                &inputs,
                Some(NewDisplayState {
                    id: 99,
                    in_mirror_set: false,
                }),
            ),
            vec![ConfigOp::PlaceNew {
                id: 99,
                x: 1728,
                y: 0,
            }]
        );
    }

    // These tests intentionally reconfigure the live display server. Run only
    // on a disposable macOS desktop, serially, with --ignored native_layout.
    struct RestoreLayout {
        layout: SavedLayout,
        owned: Vec<u32>,
    }

    fn remove_fixture_display(id: u32) -> Result<(), String> {
        remove(id)?;
        if !wait_for_offline(id) {
            eprintln!("native display fixture cleanup: display {id} stayed online after remove");
        }
        Ok(())
    }

    impl Drop for RestoreLayout {
        fn drop(&mut self) {
            for id in self.owned.drain(..).rev() {
                if let Err(error) = remove_fixture_display(id) {
                    eprintln!(
                        "native display fixture cleanup: failed to remove display {id}: {error}"
                    );
                }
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
        let config = DisplayConfigGuard::begin().unwrap();
        // In #9185 the virtual display is the master and the built-in panel follows it.
        let agent = CGDisplay::new(id);
        if let Err(error) = agent
            .configure_display_origin(config.raw(), 0, 0)
            .and_then(|()| primary.configure_display_mirror_of_display(config.raw(), &agent))
        {
            panic!("fixture mirror setup failed: {error}");
        }
        if let Err(error) = config.complete(CGConfigureOption::ConfigureForSession) {
            panic!("fixture mirror commit failed: {error}");
        }
        assert_eq!(primary.mirrors_display(), id);
        assert_eq!(CGDisplay::main().id, id);
        restore.layout.extend(id).unwrap();
        assert!(!CGDisplay::new(id).is_in_mirror_set());
        assert_eq!(CGDisplay::main().id, restore.layout.main);
        for saved in &restore.layout.displays {
            let screen = CGDisplay::new(saved.info.display_id);
            if saved.mirror_of != 0 {
                assert_eq!(screen.mirrors_display(), saved.mirror_of);
                continue;
            }
            assert_eq!(bounds_of(saved.info.display_id), saved.info);
            if let Some(mode) = &saved.mode {
                let current = screen.display_mode().unwrap();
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
            remove_fixture_display(id).unwrap();
        }
        for saved in &restore.layout.displays {
            if saved.mirror_of == 0 {
                assert_eq!(bounds_of(saved.info.display_id), saved.info);
            } else {
                assert_eq!(
                    CGDisplay::new(saved.info.display_id).mirrors_display(),
                    saved.mirror_of
                );
            }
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

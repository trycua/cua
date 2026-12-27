// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Xlib and XI2 requests on the master and slave devices.

use super::*;

pub(super) struct XlibDisplay(pub(super) *mut x11::xlib::Display);

impl Drop for XlibDisplay {
    fn drop(&mut self) {
        unsafe { x11::xlib::XCloseDisplay(self.0) };
    }
}

pub(super) fn open_display() -> Result<XlibDisplay> {
    static THREADS: LazyLock<bool> = LazyLock::new(|| unsafe { x11::xlib::XInitThreads() != 0 });
    if !*THREADS {
        bail!("XInitThreads failed");
    }
    let display = unsafe { x11::xlib::XOpenDisplay(ptr::null()) };
    if display.is_null() {
        bail!("XOpenDisplay returned null");
    }
    Ok(XlibDisplay(display))
}

pub(super) fn require_xi2(display: *mut x11::xlib::Display) -> Result<()> {
    let (mut major, mut minor) = (2, 3);
    let rc = unsafe { x11::xinput2::XIQueryVersion(display, &mut major, &mut minor) };
    if rc != 0 {
        bail!("XIQueryVersion failed with status {rc}");
    }
    Ok(())
}

pub(super) fn xi2_devices(display: *mut x11::xlib::Display) -> Result<Vec<XiDevice>> {
    let mut count = 0;
    let ptr =
        unsafe { x11::xinput2::XIQueryDevice(display, x11::xinput2::XIAllDevices, &mut count) };
    if ptr.is_null() {
        bail!("XIQueryDevice returned null");
    }
    let mut out = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
    for i in 0..count {
        let info = unsafe { *ptr.add(i as usize) };
        let name = if info.name.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(info.name) }
                .to_string_lossy()
                .into_owned()
        };
        out.push(XiDevice {
            device_id: info.deviceid,
            use_: info._use,
            attachment: info.attachment,
            enabled: info.enabled != 0,
            name,
        });
    }
    unsafe { x11::xinput2::XIFreeDeviceInfo(ptr) };
    Ok(out)
}

pub(super) fn x_server_vendor(display: *mut x11::xlib::Display) -> String {
    let ptr = unsafe { x11::xlib::XServerVendor(display) };
    if ptr.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}

/// Master pointers with their paired master keyboard (`attachment`).
pub(super) fn xi2_master_pointers(display: *mut x11::xlib::Display) -> Result<Vec<XiDevice>> {
    let mut devices = xi2_devices(display)?;
    devices.retain(|device| device.use_ == x11::xinput2::XIMasterPointer);
    Ok(devices)
}

/// The type and bytes of an 8-bit device property; `None` when the device or
/// the property does not exist, or it holds something else.
pub(super) fn xi_byte_property(
    display: *mut x11::xlib::Display,
    device_id: i32,
    atom: x11::xlib::Atom,
) -> Option<(x11::xlib::Atom, Vec<u8>)> {
    let (mut kind, mut format, mut items, mut left) = (0, 0, 0, 0);
    let mut data: *mut std::os::raw::c_uchar = ptr::null_mut();
    let status = ignoring_x_errors(display, || unsafe {
        x11::xinput2::XIGetProperty(
            display,
            device_id,
            atom,
            0,
            64,
            x11::xlib::False,
            x11::xlib::AnyPropertyType as x11::xlib::Atom,
            &mut kind,
            &mut format,
            &mut items,
            &mut left,
            &mut data,
        )
    });
    let mut bytes = Vec::new();
    if !data.is_null() {
        if format == 8 {
            bytes = unsafe { std::slice::from_raw_parts(data, items as usize) }.to_vec();
        }
        unsafe { x11::xlib::XFree(data.cast()) };
    }
    (status == x11::xlib::Success as i32 && format == 8).then_some((kind, bytes))
}

pub(super) fn write_xi_byte_property(
    display: *mut x11::xlib::Display,
    device_id: i32,
    atom: x11::xlib::Atom,
    kind: x11::xlib::Atom,
    value: &[u8],
) {
    // Xlib copies the bytes; an empty value still needs a valid pointer.
    let mut bytes = value.to_vec();
    bytes.push(0);
    ignoring_x_errors(display, || unsafe {
        x11::xinput2::XIChangeProperty(
            display,
            device_id,
            atom,
            kind,
            8,
            x11::xlib::PropModeReplace,
            bytes.as_mut_ptr(),
            value.len() as std::os::raw::c_int,
        )
    });
}

/// Poll `XIQueryDevice` until the X server has hot-added the uinput device
/// named `device_name` as a slave of kind `use_` (`XISlavePointer` /
/// `XISlaveKeyboard`). udev + xf86-input-libinput do the hotplug on a real
/// Xorg; Xvfb/Xtigervnc never will, which is what the timeout covers.
pub(super) fn wait_for_slave_id(
    req: Request<'_>,
    display: *mut x11::xlib::Display,
    device_name: &str,
    use_: i32,
    timeout: Duration,
) -> Result<i32> {
    let deadline = req.deadline(timeout);
    loop {
        let devices = xi2_devices(display)?;
        if let Some(slave) = devices
            .iter()
            .find(|d| d.use_ == use_ && d.name == device_name)
        {
            return Ok(slave.device_id);
        }
        if std::time::Instant::now() >= deadline {
            bail!("timed out waiting for X input slave device '{device_name}'");
        }
        req.pause(Duration::from_millis(50));
    }
}

pub(super) fn attach_slave_to_master(
    display: *mut x11::xlib::Display,
    slave_pointer_id: i32,
    master_pointer_id: i32,
) -> Result<()> {
    let mut change = x11::xinput2::XIAnyHierarchyChangeInfo::default();
    unsafe {
        let attach = change.attach();
        (*attach)._type = x11::xinput2::XIAttachSlave;
        (*attach).deviceid = slave_pointer_id;
        (*attach).new_master = master_pointer_id;
    }
    let rc = unsafe { x11::xinput2::XIChangeHierarchy(display, &mut change, 1) };
    unsafe { x11::xlib::XSync(display, 0) };
    if rc != 0 {
        bail!("XIChangeHierarchy(XIAttachSlave) failed with status {rc}");
    }
    Ok(())
}

/// Pin libinput's accel profile to flat so relative deltas map 1:1 onto cursor
/// movement: the default adaptive profile rescales small deltas and makes drag
/// endpoints drift off-target by a few pixels. Best-effort: the property only
/// exists under xf86-input-libinput.
pub(super) fn set_flat_pointer_accel(display: *mut x11::xlib::Display, slave_pointer_id: i32) {
    let atom = unsafe {
        x11::xlib::XInternAtom(
            display,
            c"libinput Accel Profile Enabled".as_ptr(),
            x11::xlib::True,
        )
    };
    if atom == 0 {
        return;
    }
    let Some((kind, mut profiles)) = xi_byte_property(display, slave_pointer_id, atom) else {
        return;
    };
    // Profile order is (adaptive, flat[, custom]); enable flat only.
    if (2..=8).contains(&profiles.len()) {
        profiles.fill(0);
        profiles[1] = 1;
        write_xi_byte_property(display, slave_pointer_id, atom, kind, &profiles);
    }
}

pub(super) fn warp_device(
    display: *mut x11::xlib::Display,
    pointer_id: i32,
    x: i32,
    y: i32,
) -> i32 {
    let (x, y) = (f64::from(x), f64::from(y));
    unsafe {
        let root = x11::xlib::XDefaultRootWindow(display);
        x11::xinput2::XIWarpPointer(display, pointer_id, 0, root, 0.0, 0.0, 0, 0, x, y)
    }
}

pub(super) fn warp_master_pointer(
    req: Request<'_>,
    display: *mut x11::xlib::Display,
    ids: MasterPointerIds,
    x: i32,
    y: i32,
) -> Result<()> {
    let rc = req.admit(|| warp_device(display, ids.pointer_id, x, y))?;
    // XSync (not XFlush): the button press that follows is emitted through
    // uinput on a separate kernel pipeline, and races ahead of a merely
    // queued warp request. Once XSync returns the server has executed the
    // warp, so the press lands at the warped position.
    unsafe { x11::xlib::XSync(display, 0) };
    if rc != 0 {
        bail!("XIWarpPointer failed with status {rc}");
    }
    Ok(())
}

pub(super) fn xi_mask_len() -> usize {
    (x11::xinput2::XI_LASTEVENT as usize >> 3) + 1
}

/// Look up the XInputExtension major opcode so we can recognise its
/// GenericEvent cookies on the display connection.
pub(super) fn xinput_opcode(display: *mut x11::xlib::Display) -> Option<std::os::raw::c_int> {
    let name = match CString::new("XInputExtension") {
        Ok(n) => n,
        Err(_) => return None,
    };
    let mut opcode = 0;
    let mut event = 0;
    let mut error = 0;
    let present = unsafe {
        x11::xlib::XQueryExtension(display, name.as_ptr(), &mut opcode, &mut event, &mut error)
    };
    if present != 0 {
        Some(opcode)
    } else {
        None
    }
}

/// Release a device frozen by a synchronous grab; harmless when not frozen.
pub(super) fn thaw_device(display: *mut x11::xlib::Display, device_id: i32) {
    ignoring_x_errors(display, || unsafe {
        let (mode, now) = (x11::xinput2::XIAsyncDevice, x11::xlib::CurrentTime);
        x11::xinput2::XIAllowEvents(display, device_id, mode, now)
    });
}

/// Run requests that may name a vanished device with Xlib's process-exiting
/// error handler off until the server has answered them. The handler is
/// process-wide, so callers hold the [`mpx`] lock.
pub(super) fn ignoring_x_errors<T>(
    display: *mut x11::xlib::Display,
    requests: impl FnOnce() -> T,
) -> T {
    unsafe extern "C" fn ignore(
        _display: *mut x11::xlib::Display,
        _event: *mut x11::xlib::XErrorEvent,
    ) -> std::os::raw::c_int {
        0
    }
    let previous = unsafe { x11::xlib::XSetErrorHandler(Some(ignore)) };
    let result = requests();
    unsafe {
        x11::xlib::XSync(display, 0);
        x11::xlib::XSetErrorHandler(previous);
    }
    result
}

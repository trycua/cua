// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! GTK3 reads XI2 events. Xvfb has no uinput hotplug, but creates a dedicated
//! XTEST slave for each XI2 master. Send device button events to that slave
//! only. Core XTEST, including after XISetClientPointer, could reach the user's
//! pointer if the extra master disappeared. Never use it here.

use super::*;
use std::os::fd::AsRawFd;
use x11rb::protocol::{
    xfixes::ConnectionExt as _,
    xinput::{self, ConnectionExt as _, DeviceType, XIDeviceInfo},
    xtest::ConnectionExt as _,
};

/// These WMs use core click-to-focus grabs. An XIAllMasterDevices button
/// grab on a different WM could activate the target even with send_core off.
fn supported_server(x: &focus_guard::X) -> bool {
    // Xvfb -displayfd has no .X<N>-lock. Attest the server on this
    // connection. A forwarded display cannot borrow a local lock file.
    crate::proc_fs::peer_pid(x.conn.stream().as_raw_fd())
        .ok()
        .and_then(|pid| crate::proc_fs::running_executable(pid as u32))
        .is_some_and(|exe| exe.is_system_program(&["Xvfb"]))
        && matches!(x.window_manager().as_deref(), Some("Openbox" | "Xfwm4"))
}

/// Server support for an unmodified, primary-button GTK3 drag. The actual
/// gesture also requires an exposed path and a verified private XTEST slave.
pub fn gtk3_drag_available() -> bool {
    crate::desktop::desktop() == crate::desktop::Desktop::X11
        && !crate::desktop::kde_x11()
        && focus_guard::X::open()
            .is_ok_and(|x| supported_server(&x) && button_base(&x.conn).is_ok())
}

fn button_base(conn: &RustConnection) -> Result<u8> {
    let xi = conn
        .query_extension(xinput::X11_EXTENSION_NAME.as_bytes())?
        .reply()?;
    let version = conn.xinput_xi_query_version(2, 3)?.reply()?;
    let xtest = conn.xtest_get_version(2, 2)?.reply()?;
    if !xi.present
        || !(64..=127 - xinput::DEVICE_BUTTON_RELEASE_EVENT).contains(&xi.first_event)
        || version.major_version < 2
        || (xtest.major_version, xtest.minor_version) < (2, 2)
    {
        bail!("device-specific XTEST input is unavailable");
    }
    Ok(xi.first_event)
}

fn private_slave(pair: &ClaimedPair, devices: &[XIDeviceInfo]) -> Option<u8> {
    let master = u16::try_from(pair.pointer_id).ok()?;
    let base = pair.pointer_name.strip_suffix(" pointer")?;
    if !base.starts_with(MasterEvents::XiOnly.prefix())
        || !devices.iter().any(|d| {
            d.enabled
                && d.deviceid == master
                && d.type_ == DeviceType::MASTER_POINTER
                && i32::from(d.attachment) == pair.keyboard_id
                && d.name == pair.pointer_name.as_bytes()
        })
        || !devices.iter().any(|d| {
            d.enabled
                && i32::from(d.deviceid) == pair.keyboard_id
                && d.type_ == DeviceType::MASTER_KEYBOARD
                && d.attachment == master
                && d.name == format!("{base} keyboard").as_bytes()
        })
    {
        return None;
    }
    let mut slaves = devices
        .iter()
        .filter(|d| d.type_ == DeviceType::SLAVE_POINTER && d.attachment == master);
    let slave = slaves.next()?;
    // XI1 device ids reserve the high bit for MORE_EVENTS.
    (slaves.next().is_none()
        && slave.enabled
        && (2..=127).contains(&slave.deviceid)
        && slave.name == format!("{base} XTEST pointer").as_bytes())
    .then_some(slave.deviceid as u8)
}

struct Pointer<'a> {
    req: Request<'a>,
    x: &'a focus_guard::X,
    master: u16,
    slave: u8,
    event_base: u8,
    pressed: bool,
}

impl<'a> Pointer<'a> {
    fn button(&self, event: u8) -> Result<x11rb::cookie::VoidCookie<'a, RustConnection>> {
        let cookie = self.x.conn.xtest_fake_input(
            self.event_base + event,
            1,
            0,
            x11rb::NONE,
            0,
            0,
            self.slave,
        )?;
        self.x.conn.flush()?;
        Ok(cookie)
    }

    fn press(&mut self) -> Result<()> {
        self.req
            .admit(|| {
                self.pressed = true;
                self.button(xinput::DEVICE_BUTTON_PRESS_EVENT)
            })??
            .check()?;
        Ok(())
    }

    fn warp(&self, (x, y): (i32, i32)) -> Result<()> {
        let dx = i32::from(i16::try_from(x)?) << 16;
        let dy = i32::from(i16::try_from(y)?) << 16;
        self.req
            .admit(|| {
                let cookie = self.x.conn.xinput_xi_warp_pointer(
                    0,
                    self.x.root,
                    0,
                    0,
                    0,
                    0,
                    dx,
                    dy,
                    self.master,
                )?;
                self.x.conn.flush()?;
                Ok::<_, anyhow::Error>(cookie)
            })??
            .check()?;
        Ok(())
    }

    fn check(&self, (x, y): (i32, i32)) -> Result<()> {
        let state = self
            .x
            .conn
            .xinput_xi_query_pointer(self.x.root, self.master)?
            .reply()?;
        if !state.same_screen
            || (state.root_x >> 16, state.root_y >> 16) != (x, y)
            || state.buttons.first().copied().unwrap_or_default() != u32::from(self.pressed) << 1
            || state.buttons.iter().skip(1).any(|&word| word != 0)
            || state.mods.effective != 0
        {
            bail!("unexpected position, buttons or modifiers on the private drag pointer");
        }
        Ok(())
    }

    fn release(&mut self) -> Result<()> {
        if self.pressed {
            self.button(xinput::DEVICE_BUTTON_RELEASE_EVENT)?.check()?;
            self.pressed = false;
        }
        Ok(())
    }
}

impl Drop for Pointer<'_> {
    fn drop(&mut self) {
        // Button-up is cleanup, including after cancellation or a failed motion.
        let _ = self.release();
    }
}

struct Lease {
    mode: MasterMode,
    display: XlibDisplay,
    pair: ClaimedPair,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.mode.release_pair(
            self.display.0,
            self.pair.pointer_id,
            &self.pair.pointer_name,
        );
    }
}

struct CursorHideGuard<'a> {
    conn: &'a RustConnection,
    window: u32,
}

impl<'a> CursorHideGuard<'a> {
    /// Xvfb 21.1.22 with a compositor (`picom --backend xrender`) segfaults in
    /// `miSpriteBlockHandler` when a client exits after an XDnD drag performed
    /// by a `send_core=0` XI2 master pointer. Hiding the cursor on the target
    /// window for the duration of the drag prevents `miSprite` from retaining a
    /// dangling sprite reference while leaving every other window untouched.
    fn acquire(conn: &'a RustConnection, window: u64) -> Option<Self> {
        let window = u32::try_from(window).ok()?;
        let version = conn.xfixes_query_version(4, 0).ok()?.reply().ok()?;
        if version.major_version < 4 {
            return None;
        }
        conn.xfixes_hide_cursor(window).ok()?.check().ok()?;
        Some(Self { conn, window })
    }
}

impl Drop for CursorHideGuard<'_> {
    fn drop(&mut self) {
        if let Ok(cookie) = self.conn.xfixes_show_cursor(self.window) {
            let _ = cookie.check();
        }
    }
}

pub(crate) fn send_gtk3_drag(
    req: Request<'_>,
    pid: u32,
    cursor_id: &str,
    drag: &VirtualPointerDrag,
) -> Result<PointerEffect> {
    let mut pool = mpx();
    pool.track(req, std::iter::once(cursor_id))?;
    let x = focus_guard::X::open()?;
    let target = drag.target_window;
    if drag.path.len() < 2
        || drag.button != 1
        || !supported_server(&x)
        || !crate::x11::window_belongs_to_pid_on(&x.conn, target, pid)
    {
        bail!("unsupported or stale GTK3 drag target");
    }
    let start = drag.path[0];
    let end = *drag.path.last().expect("path has at least two points");
    // Reject invalid waypoints before any arithmetic on untrusted coordinates.
    for &(px, py) in &drag.path {
        check_point(&x, target, px, py)?;
    }
    let exact = |(x, y): (i32, i32)| (f64::from(x), f64::from(y));
    let path = DragPath::through(drag.path.iter().copied().map(exact).collect(), drag.steps);
    let points = || {
        path.points()
            .map(|(x, y)| (x.round() as i32, y.round() as i32))
    };
    // Refuse a covered drop before generating even a press. Recheck while
    // moving in case the user brings a window across the path.
    for (px, py) in points().take(path.step_count().saturating_sub(1)) {
        check_point(&x, target, px, py)?;
    }
    let event_base = button_base(&x.conn)?;
    let display = open_display()?;
    require_xi2(display.0)?;
    if req.abandoned().is_some() {
        return Err(action::out_of_time());
    }
    let pair = MasterEvents::XiOnly.take(
        pool.mode,
        display.0,
        &pool.master_pointer_name(cursor_id),
        PairPreference::Any,
    )?;
    let lease = Lease {
        display,
        pair,
        mode: pool.mode,
    };
    let devices = x.conn.xinput_xi_query_device(0u16)?.reply()?.infos;
    let _cursor_hide = CursorHideGuard::acquire(&x.conn, target);
    let mut pointer = Pointer {
        req,
        x: &x,
        master: lease.pair.pointer_id.try_into()?,
        slave: private_slave(&lease.pair, &devices).context("no private XTEST pointer")?,
        event_base,
        pressed: false,
    };
    let before = PointerObservation::read(lease.display.0, &x, None, end);
    pointer.warp(start)?;
    pointer.check(start)?;
    let cover = check_point(&x, target, start.0, start.1)?;
    if !crate::x11::window_belongs_to_pid_on(&x.conn, target, pid) {
        bail!("GTK3 drag target changed owner before button-down");
    }
    pointer.press()?;
    pointer.check(start)?;
    req.pause(Duration::from_millis(40));
    let delay = path.pause(Duration::from_millis(drag.duration_ms));
    for point in points() {
        // TargetOccluded promises no input was sent. That is only true
        // before the press. Once held, report interruption without retry.
        check_point(&x, target, point.0, point.1).map_err(|_| {
            anyhow!(
                "The drag path changed after button-down. Check the target state before retrying."
            )
        })?;
        pointer.warp(point)?;
        req.pause(delay);
    }
    req.pause(Duration::from_millis(20));
    pointer.check(end)?;
    let release = before_release();
    pointer.release()?;
    pointer.check(end)?;
    wait_for_pointer_effect(req, release);
    let mut effect = before.finish(lease.display.0);
    effect.retargeted_to = cover;
    Ok(effect)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abandoned_gtk3_drag_returns_before_opening_x11() {
        let _display = crate::test_env::unreachable_x11_display();
        let action = action::Action::new(Duration::from_secs(30));
        let request = action.clone();
        let pool = mpx();
        let (ready, started) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let drag = VirtualPointerDrag {
                target_window: 1,
                button: 1,
                path: vec![(1, 1), (2, 2)],
                duration_ms: 0,
                steps: 1,
            };
            ready.send(()).unwrap();
            send_gtk3_drag(Request::new(&request), 1, "cancelled", &drag)
        });
        started.recv().unwrap();
        action.abandon();
        drop(pool);
        let error = worker.join().unwrap().unwrap_err();
        assert_eq!(error.to_string(), action::out_of_time().to_string());
        assert!(!lock(&HELD_MPX_KEYS).contains("cancelled"));
    }

    #[test]
    fn gtk3_drag_publishes_key_until_pool_guard_drops() {
        let id = "__cua_runtime_gtk3_pub:default";
        let mut pool = mpx();
        pool.track(Request::default(), std::iter::once(id)).unwrap();
        assert!(lock(&HELD_MPX_KEYS).contains(id));
        drop(pool);
        assert!(!lock(&HELD_MPX_KEYS).contains(id));
    }

    fn devices() -> (ClaimedPair, Vec<XIDeviceInfo>) {
        let pair = ClaimedPair {
            pointer_id: 8,
            keyboard_id: 9,
            pointer_name: "CUA-XI2 test pointer".into(),
            added: true,
        };
        let device = |deviceid, type_, attachment, name: &str| XIDeviceInfo {
            deviceid,
            type_,
            attachment,
            enabled: true,
            name: name.as_bytes().to_vec(),
            classes: vec![],
        };
        let devices = vec![
            device(2, DeviceType::MASTER_POINTER, 3, "Virtual core pointer"),
            device(
                4,
                DeviceType::SLAVE_POINTER,
                2,
                "Virtual core XTEST pointer",
            ),
            device(8, DeviceType::MASTER_POINTER, 9, &pair.pointer_name),
            device(
                10,
                DeviceType::SLAVE_POINTER,
                8,
                "CUA-XI2 test XTEST pointer",
            ),
            device(9, DeviceType::MASTER_KEYBOARD, 8, "CUA-XI2 test keyboard"),
        ];
        (pair, devices)
    }

    #[test]
    fn only_the_dedicated_xtest_slave_of_this_xi_only_master_can_press() {
        let (pair, devices) = devices();
        assert_eq!(private_slave(&pair, &devices), Some(10));
        let mut changed = devices.clone();
        changed[3].attachment = 2;
        assert_eq!(private_slave(&pair, &changed), None);
        changed[1].attachment = 8;
        assert_eq!(private_slave(&pair, &changed), None);
        changed[3].attachment = 8;
        assert_eq!(private_slave(&pair, &changed), None);
        for i in [2, 3, 4] {
            let mut changed = devices.clone();
            changed[i].enabled = false;
            assert_eq!(private_slave(&pair, &changed), None);
            changed[i].enabled = true;
            changed[i].name.push(b'x');
            assert_eq!(private_slave(&pair, &changed), None);
        }
        for id in [0, 1, 128, 256] {
            let mut changed = devices.clone();
            changed[3].deviceid = id;
            assert_eq!(private_slave(&pair, &changed), None);
        }
    }

    #[test]
    fn core_and_xi_only_pool_names_are_disjoint_and_recoverable() {
        let owner = mpx_owner::Owner::current().unwrap();
        let core = master_pointer_device_name(&owner.master_name(42));
        let xi = core.replacen(
            MasterEvents::Core.prefix(),
            MasterEvents::XiOnly.prefix(),
            1,
        );
        assert!(!core.starts_with(MasterEvents::XiOnly.prefix()));
        assert!(!xi.starts_with(MasterEvents::Core.prefix()));
        for name in [core, xi] {
            assert_eq!(
                mpx_owner::Owner::from_pointer_name(&name),
                Some(owner.clone())
            );
        }
        let (mut pair, mut devices) = devices();
        pair.pointer_name = "CUA test pointer".to_owned();
        devices[2].name = pair.pointer_name.as_bytes().to_vec();
        devices[3].name = b"CUA test XTEST pointer".to_vec();
        assert_eq!(private_slave(&pair, &devices), None);
    }
}

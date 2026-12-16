// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Explicit opt-in for disposable Xvfb sessions. Xvfb has no uinput hotplug,
//! but a new XI2 master already has its own XTEST slave. Select it as the
//! client pointer of one private connection. Core delivery must be disabled
//! on that master or the WM sees the press as a request to focus the app.
//! The matching keyboard follows its pointer. Never focus the window with
//! XISetFocus, which can also change the WM's active window.

mod keyboard;
pub(crate) use keyboard::Keys;

use super::{
    action, claim_from_pool, free_master_pair, master_pointer_name, open_display, MPX_OP_LOCK,
};
use anyhow::{ensure, Context, Result};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use x11rb::connection::Connection;
use x11rb::protocol::shape::{ConnectionExt as _, SK};
use x11rb::protocol::xinput::ConnectionExt as _;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as _, MapState, Window, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

static AUTHORIZED: AtomicU32 = AtomicU32::new(0);
const PREFIX: &str = "CUA-XI2 ";

/// Only the local host can opt in. A model argument cannot choose a display,
/// enable this route or expand the authorized PID.
pub struct Grant(());

impl Drop for Grant {
    fn drop(&mut self) {
        AUTHORIZED.store(0, Ordering::Release);
    }
}

pub fn authorize(pid: u32) -> Result<Grant> {
    ensure!(
        pid != 0 && crate::desktop::desktop() == crate::desktop::Desktop::X11,
        "private pointer requires Linux Xvfb"
    );
    let (conn, _) = RustConnection::connect(None)?;
    xvfb(conn.stream().as_raw_fd())?;
    ensure!(
        AUTHORIZED
            .compare_exchange(0, pid, Ordering::AcqRel, Ordering::Acquire)
            .is_ok(),
        "a private pointer session is already active"
    );
    Ok(Grant(()))
}

pub(crate) fn enabled(pid: u32) -> bool {
    pid != 0 && AUTHORIZED.load(Ordering::Acquire) == pid
}

/// The screenshot can see behind a covering window. A private pointer
/// cannot. Expose just the intersections in screenshot coordinates, never
/// another client's ID, pixels, PID or title. Allow a margin for decorations.
/// Override-redirect popups are absent. Hit testing is still mandatory.
pub fn drag_obstructions(pid: u32, xid: u64, pixels: (u64, u64)) -> Result<Vec<[u64; 4]>> {
    ensure!(enabled(pid), "private pointer disabled");
    let (c, screen) = RustConnection::connect(None)?;
    xvfb(c.stream().as_raw_fd())?;
    let root = c.setup().roots[screen].root;
    let target = Window::try_from(xid)?;
    ensure!(
        crate::x11::get_window_pid(&c, target)? == Some(pid),
        "private target changed"
    );
    let (stack, source) = crate::x11::get_window_list(&c, root)?;
    ensure!(
        source == crate::x11::WindowSource::ClientList,
        "unknown stacking order"
    );
    let index = stack
        .iter()
        .position(|&w| w == target)
        .context("missing target")?;
    let g = c.get_geometry(target)?.reply()?;
    let mut masks = Vec::new();
    for &above in stack[index + 1..].iter().rev().take(32) {
        if c.get_window_attributes(above)?.reply()?.map_state != MapState::VIEWABLE {
            continue;
        }
        let pos = c.translate_coordinates(above, target, 0, 0)?.reply()?;
        let other = c.get_geometry(above)?.reply()?;
        if let (Some((left, right)), Some((top, bottom))) = (
            clip(pos.dst_x, other.width, g.width, pixels.0),
            clip(pos.dst_y, other.height, g.height, pixels.1),
        ) {
            masks.push([
                left.saturating_sub(8),
                top.saturating_sub(32),
                right.saturating_add(8).min(pixels.0),
                bottom.saturating_add(8).min(pixels.1),
            ]);
            if masks.len() == 8 {
                break;
            }
        }
    }
    Ok(masks)
}

fn clip(start: i16, size: u16, extent: u16, pixels: u64) -> Option<(u64, u64)> {
    let lo = i32::from(start).max(0);
    let hi = (i32::from(start) + i32::from(size)).min(i32::from(extent));
    if hi <= lo || pixels == 0 {
        return None;
    }
    let a = (lo as u64).checked_mul(pixels)? / u64::from(extent);
    let b = (hi as u64).checked_mul(pixels)?.div_ceil(u64::from(extent));
    Some((a, b))
}

// Check the server on this socket. The presence of an unrelated Xvfb process
// on a workstation is not evidence that DISPLAY points at it.
fn xvfb(fd: RawFd) -> Result<libc::pid_t> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of_val(&cred) as libc::socklen_t;
    // SAFETY: fd is borrowed from the live connection. The correctly sized
    // ucred and length remain writable through getsockopt.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    ensure!(
        rc == 0
            && len as usize == std::mem::size_of_val(&cred)
            && cred.pid > 0
            && cred.uid == unsafe { libc::geteuid() }
            && std::fs::read_link(format!("/proc/{}/exe", cred.pid))
                .ok()
                .as_deref()
                .and_then(std::path::Path::file_name)
                == Some("Xvfb".as_ref()),
        "private pointer requires a local, same-user Xvfb server"
    );
    Ok(cred.pid)
}

struct Display(*mut x11::xlib::Display);
impl Drop for Display {
    fn drop(&mut self) {
        // SAFETY: open_display returned a new connection owned by this guard.
        unsafe {
            x11::xlib::XCloseDisplay(self.0);
        }
    }
}

struct Pair<'a> {
    display: &'a Display,
    id: i32,
}
impl Drop for Pair<'_> {
    fn drop(&mut self) {
        // Removing masters crashes some toolkits. Park the pointer and
        // return it to the separate non-core pool until this Xvfb exits.
        free_master_pair(self.display.0, self.id);
    }
}

struct Pointer<'a> {
    conn: &'a RustConnection,
    device: u16,
    keyboard: u16,
    root: Window,
    target: Window,
    pid: u32,
    origin: (i16, i16),
    size: (u16, u16),
}

// Pair::drop parks the pointer using a second connection. Release the
// server even during unwinding, before parking can block on the grab.
struct ServerGrab<'a>(&'a RustConnection);
impl Drop for ServerGrab<'_> {
    fn drop(&mut self) {
        let _ = self.0.ungrab_server();
        let _ = self.0.flush();
    }
}

impl Pointer<'_> {
    fn selected(&self) -> Result<()> {
        let assigned = self
            .conn
            .xinput_xi_get_client_pointer(x11rb::NONE)?
            .reply()?;
        ensure!(
            assigned.set && assigned.deviceid == self.device,
            "private pointer no longer selected"
        );
        Ok(())
    }

    // GTK's drag icon is itself a mapped 32x32 window. Moving downwards
    // can hit the icon on *every* sample. Only during a held gesture, look
    // through this app's own DND icon to the next input-bearing sibling.
    // An intervening dialog, popup or other app must still stop the drag.
    fn below_icon(&self, icon: Window, x: i16, y: i16) -> Result<Window> {
        let c = self.conn;
        if crate::x11::get_window_pid(c, icon)? != Some(self.pid)
            || !c.get_window_attributes(icon)?.reply()?.override_redirect
        {
            return Ok(icon);
        }
        let prop = crate::x11::get_atom(c, "_NET_WM_WINDOW_TYPE")?;
        let dnd = crate::x11::get_atom(c, "_NET_WM_WINDOW_TYPE_DND")?;
        let kind = c
            .get_property(false, icon, prop, AtomEnum::ATOM, 0, 1)?
            .reply()?;
        if kind.value32().and_then(|mut v| v.next()) != Some(dnd) {
            return Ok(icon);
        }
        let stack = c.query_tree(self.root)?.reply()?.children;
        let index = stack
            .iter()
            .position(|&w| w == icon)
            .context("drag icon changed")?;
        for &w in stack[..index].iter().rev().take(64) {
            if c.get_window_attributes(w)?.reply()?.map_state != MapState::VIEWABLE {
                continue;
            }
            let pos = c.translate_coordinates(self.root, w, x, y)?.reply()?;
            if c.shape_get_rectangles(w, SK::INPUT)?
                .reply()?
                .rectangles
                .iter()
                .any(|r| {
                    let dx = i32::from(pos.dst_x) - i32::from(r.x);
                    let dy = i32::from(pos.dst_y) - i32::from(r.y);
                    (0..i32::from(r.width)).contains(&dx) && (0..i32::from(r.height)).contains(&dy)
                })
            {
                return Ok(w);
            }
        }
        Ok(x11rb::NONE)
    }

    fn check(&self, x: i32, y: i32, held: bool) -> Result<()> {
        ensure!(self.exposed(x, y, held)?, "private input target is covered");
        Ok(())
    }

    fn exposed(&self, x: i32, y: i32, held: bool) -> Result<bool> {
        ensure!(enabled(self.pid), "private pointer revoked");
        let c = self.conn;
        let g = c.get_geometry(self.target)?.reply()?;
        let pos = c
            .translate_coordinates(self.target, self.root, 0, 0)?
            .reply()?;
        ensure!(
            pos.same_screen
                && self.origin == (pos.dst_x, pos.dst_y)
                && self.size == (g.width, g.height)
                && crate::x11::get_window_pid(c, self.target)? == Some(self.pid)
                && c.get_window_attributes(self.target)?.reply()?.map_state == MapState::VIEWABLE,
            "private input target changed"
        );
        ensure!(
            x >= 0 && y >= 0 && x < i32::from(g.width) && y < i32::from(g.height),
            "private input point outside target"
        );
        let sx = i16::try_from(i32::from(pos.dst_x) + x)?;
        let sy = i16::try_from(i32::from(pos.dst_y) + y)?;
        // Follow the hit-tested path through WM frames. Never retarget to
        // another window, even a modal belonging to the same application.
        let mut w = self.root;
        for _ in 0..16 {
            let mut next = c
                .translate_coordinates(self.root, w, sx, sy)?
                .reply()?
                .child;
            if held && w == self.root && next != x11rb::NONE && next != self.target {
                next = self.below_icon(next, sx, sy)?;
            }
            if next == self.target {
                return Ok(true);
            }
            if next == 0 || next == w {
                break;
            }
            w = next;
        }
        Ok(false)
    }

    fn move_to(&self, x: i32, y: i32, held: bool) -> Result<()> {
        self.check(x, y, held)?;
        let px = x.checked_mul(65536).context("invalid X coordinate")?;
        let py = y.checked_mul(65536).context("invalid Y coordinate")?;
        action::admit(|| {
            self.conn.xinput_xi_warp_pointer(
                x11rb::NONE,
                self.target,
                0,
                0,
                0,
                0,
                px,
                py,
                self.device,
            )
        })??
        .check()?;
        let p = self
            .conn
            .xinput_xi_query_pointer(self.target, self.device)?
            .reply()?;
        ensure!(
            p.same_screen && p.win_x == px && p.win_y == py,
            "private pointer missed target"
        );
        Ok(())
    }

    fn release(&self) -> Result<()> {
        self.selected()?;
        // Balance an accepted press even on cancellation or loss of the
        // original window. Never fall back to an unverified client pointer.
        self.conn
            .xtest_fake_input(BUTTON_RELEASE_EVENT, 1, 0, self.root, 0, 0, 0)?
            .check()?;
        Ok(())
    }

    /// Recheck ownership and coverage without allowing another X client
    /// to move the window between the check and the press. Never sleep or
    /// use another X connection inside this scope.
    fn at(&self, (x, y): (i32, i32)) -> Result<ServerGrab<'_>> {
        let c = self.conn;
        let request = c.grab_server()?;
        let guard = ServerGrab(c);
        request.check()?;
        self.selected()?;
        self.check(x, y, false)?;
        let pos = c
            .xinput_xi_query_pointer(self.target, self.device)?
            .reply()?;
        ensure!(
            pos.same_screen && pos.win_x == x << 16 && pos.win_y == y << 16,
            "private pointer moved"
        );
        ensure!(
            super::focus_guard::live::active(self.pid, self.target.into()),
            "private input revoked"
        );
        Ok(guard)
    }

    fn press(&self, at: (i32, i32)) -> Result<Held<'_>> {
        let _guard = self.at(at)?;
        let pending = action::admit(|| {
            self.conn
                .xtest_fake_input(BUTTON_PRESS_EVENT, 1, 0, self.root, 0, 0, 0)
        })??;
        let held = Held(self, true);
        pending.check()?;
        Ok(held)
    }
}

struct Held<'a>(&'a Pointer<'a>, bool);
impl Drop for Held<'_> {
    fn drop(&mut self) {
        if self.1 {
            let _ = self.0.release();
        }
    }
}

fn with_pointer<T>(pid: u32, xid: u64, send: impl FnOnce(&Pointer<'_>) -> Result<T>) -> Result<T> {
    ensure!(enabled(pid), "private input disabled");
    let _lock = MPX_OP_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (conn, screen) = RustConnection::connect(None)?;
    let server = xvfb(conn.stream().as_raw_fd())?;
    conn.xinput_xi_query_version(2, 2)?.reply()?;
    conn.xtest_get_version(2, 2)?.reply()?;
    let root = conn.setup().roots[screen].root;
    let target = u32::try_from(xid)?;
    let origin = conn.translate_coordinates(target, root, 0, 0)?.reply()?;
    let g = conn.get_geometry(target)?.reply()?;
    let display = Display(open_display()?);
    // SAFETY: the guard owns a valid Xlib connection through pair release.
    let (fd, rc) = unsafe {
        let (mut major, mut minor) = (2, 2);
        (
            x11::xlib::XConnectionNumber(display.0),
            x11::xinput2::XIQueryVersion(display.0, &mut major, &mut minor),
        )
    };
    ensure!(rc == 0 && xvfb(fd)? == server, "unverified Xvfb connection");
    let base = format!("{PREFIX}{}", master_pointer_name("input"));
    let claim = claim_from_pool(display.0, &base, PREFIX, false)?;
    let pair = Pair {
        display: &display,
        id: claim.pointer_id,
    };
    let device = u16::try_from(pair.id)?;
    ensure!(device > 3, "refusing core pointer");
    conn.xinput_xi_set_client_pointer(x11rb::NONE, device)?
        .check()?;
    let pointer = Pointer {
        conn: &conn,
        device,
        keyboard: u16::try_from(claim.keyboard_id)?,
        root,
        target,
        pid,
        origin: (origin.dst_x, origin.dst_y),
        size: (g.width, g.height),
    };
    pointer.selected()?;
    send(&pointer)
}

pub(crate) fn click(pid: u32, xid: u64, point: (i32, i32)) -> Result<()> {
    with_pointer(pid, xid, |p| gesture(p, point, point, 0, 0))
}

/// A covered button can still take an accessible action. Once a gesture
/// starts never try that second route, even if an acknowledgement is lost.
pub(crate) fn click_if_exposed(pid: u32, xid: u64, point: (i32, i32)) -> Result<bool> {
    with_pointer(pid, xid, |p| {
        if !p.exposed(point.0, point.1, false)? {
            return Ok(false);
        }
        gesture(p, point, point, 0, 0)
            .map_err(|e| crate::atspi::InputMayHaveLanded(e.to_string()))?;
        Ok(true)
    })
}

/// X11 represents a wheel detent as a button pair. Revalidate each
/// pair separately without ever holding the server across a delay.
pub(crate) fn scroll(pid: u32, xid: u64, at: (i32, i32), button: u8, count: usize) -> Result<()> {
    ensure!(
        (4..=7).contains(&button) && (1..=50).contains(&count),
        "invalid wheel request"
    );
    with_pointer(pid, xid, |p| {
        p.move_to(at.0, at.1, false)?;
        for _ in 0..count {
            let _guard = p.at(at)?;
            let events = action::admit(|| {
                [BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT]
                    .map(|event| p.conn.xtest_fake_input(event, button, 0, p.root, 0, 0, 0))
            })?;
            p.conn.flush()?;
            for event in events {
                event?.check()?;
            }
        }
        Ok(())
    })
}

pub(crate) fn drag(
    pid: u32,
    xid: u64,
    from: (i32, i32),
    to: (i32, i32),
    steps: usize,
    ms: u64,
) -> Result<()> {
    ensure!(
        enabled(pid) && (1..=200).contains(&steps) && ms <= 10_000,
        "invalid private drag request"
    );
    super::focus_guard::edit(pid, || {
        with_pointer(pid, xid, |p| gesture(p, from, to, steps, ms))
    })
}

fn gesture(
    pointer: &Pointer<'_>,
    from: (i32, i32),
    to: (i32, i32),
    steps: usize,
    ms: u64,
) -> Result<()> {
    let point = |i: usize| {
        let lerp = |a: i32, b: i32| a + (b - a) * i as i32 / steps as i32;
        (lerp(from.0, to.0), lerp(from.1, to.1))
    };
    // Reject an already-obstructed path before pressing. The second hit
    // test at each actual motion also catches windows that appear later.
    pointer.check(from.0, from.1, false)?;
    pointer.check(to.0, to.1, false)?;
    for i in 1..steps {
        let (x, y) = point(i);
        pointer.check(x, y, false)?;
    }
    pointer.move_to(from.0, from.1, false)?;
    crate::interaction::pause(Duration::from_millis(40));
    let mut held = pointer.press(from)?;
    crate::interaction::pause(Duration::from_millis(40));
    for i in 1..=steps {
        let (x, y) = point(i);
        pointer.move_to(x, y, true)?;
        crate::interaction::pause(Duration::from_millis(ms / steps as u64));
    }
    pointer.release()?;
    held.1 = false;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn obstruction_hints_clip_to_target_and_round_out_at_screenshot_scale() {
        assert_eq!(clip(-10, 101, 200, 100), Some((0, 46)));
        assert_eq!(clip(49, 800, 200, 100), Some((24, 100)));
        assert_eq!(clip(45, 1, 200, 100), Some((22, 23)));
        assert_eq!(clip(200, 4, 200, 100), None);
        assert_eq!(clip(-100, 100, 200, 100), None);
        assert_eq!(clip(0, 10, 0, 100), None);
    }
}

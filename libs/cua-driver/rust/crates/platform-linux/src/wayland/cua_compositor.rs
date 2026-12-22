// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The private compositor's v1 control socket. Inventory, window capture,
//! focus changes and input use the same handshake and pinned process instance.
//! Every command is acknowledged before the next can be sent.
//!
//! The compositor renders the target toplevel's own scene subtree (its
//! surface, subsurfaces and popups) into an offscreen buffer and passes the
//! pixels back over the control socket as a memfd. Nothing outside that
//! subtree is drawn, so a window stacked above the target never shows and the
//! target is never focused or raised to be captured. The control socket must
//! belong to the same compositor process as `WAYLAND_DISPLAY`, the one the
//! window was listed on.

use std::io::IoSliceMut;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use super::{evdev_pointer_button, MAX_DRAG_STEPS};
use crate::input::action;
use crate::interaction::Prepared;
use crate::session::{self, Compositor, LinuxSession};
use crate::x11::WindowInfo;
use cua_driver_core::action_record::{ActionTransport, RequestedDelivery};

const TIMEOUT: Duration = Duration::from_secs(5);

/// The compositor's `s <pid>` reply: the window's size in pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Image {
    width: u32,
    height: u32,
}

impl Image {
    /// Parse a reply. A compositor refusal (`err <reason>`) is returned as
    /// that reason, so the caller's error names it.
    fn parse(line: &str) -> Result<Self> {
        let line = line.trim();
        if let Some(reason) = line.strip_prefix("err") {
            bail!("cua-compositor refused window capture: {}", reason.trim());
        }
        let fields = line.split_whitespace().collect::<Vec<_>>();
        let ["image", width, height] = fields[..] else {
            bail!("unexpected cua-compositor capture reply: {line:?}");
        };
        let image = Self {
            width: width.parse()?,
            height: height.parse()?,
        };
        if image.width == 0 || image.height == 0 {
            bail!("cua-compositor returned an empty window image");
        }
        Ok(image)
    }

    fn byte_len(self) -> Result<usize> {
        (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .context("invalid compositor image size")
    }
}

/// Read one reply line and the descriptor sent with it, if any.
fn recv_line(stream: &UnixStream, deadline: Instant) -> Result<(String, Option<OwnedFd>)> {
    let mut line = Vec::new();
    let mut received = None;
    while !line.ends_with(b"\n") {
        anyhow::ensure!(line.len() < 4096, "oversized compositor reply");
        stream.set_read_timeout(Some(remaining(deadline)?))?;
        let mut chunk = [0u8; 256];
        let (read, fd) = recv_with_fd(stream.as_raw_fd(), &mut chunk)?;
        if read == 0 {
            bail!("cua-compositor closed the connection before responding");
        }
        if let Some(fd) = fd {
            if received.replace(fd).is_some() {
                bail!("cua-compositor sent more than one descriptor");
            }
        }
        line.extend_from_slice(&chunk[..read]);
    }
    anyhow::ensure!(
        !line[..line.len() - 1].contains(&b'\n'),
        "unsolicited compositor reply"
    );
    Ok((String::from_utf8(line)?, received))
}

fn recv_with_fd(socket: RawFd, buffer: &mut [u8]) -> Result<(usize, Option<OwnedFd>)> {
    let mut iov = [IoSliceMut::new(buffer)];
    let mut control = [0usize; 16];
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = iov.as_mut_ptr().cast();
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = std::mem::size_of_val(&control) as _;
    let read = unsafe { libc::recvmsg(socket, &mut message, libc::MSG_CMSG_CLOEXEC) };
    if read < 0 {
        let error = std::io::Error::last_os_error();
        if matches!(
            error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ) {
            bail!("cua-compositor did not respond within the timeout");
        }
        return Err(error).context("cua-compositor read failed");
    }
    let mut fds = Vec::new();
    let mut header = unsafe { libc::CMSG_FIRSTHDR(&message) };
    while !header.is_null() {
        let cmsg = unsafe { &*header };
        if cmsg.cmsg_level == libc::SOL_SOCKET && cmsg.cmsg_type == libc::SCM_RIGHTS {
            let data = unsafe { libc::CMSG_DATA(header) }.cast::<RawFd>();
            let count = (cmsg.cmsg_len as usize - unsafe { libc::CMSG_LEN(0) } as usize)
                / std::mem::size_of::<RawFd>();
            for index in 0..count {
                let fd = unsafe { data.add(index).read_unaligned() };
                fds.push(unsafe { OwnedFd::from_raw_fd(fd) });
            }
        }
        header = unsafe { libc::CMSG_NXTHDR(&message, header) };
    }
    if message.msg_flags & libc::MSG_CTRUNC != 0 {
        bail!("cua-compositor sent more descriptors than expected");
    }
    if fds.len() > 1 {
        bail!("cua-compositor sent more than one descriptor");
    }
    Ok((read as usize, fds.pop()))
}

/// Request window pixels for `pid` over a control connection whose peer must
/// be the `compositor` process.
fn remaining(deadline: Instant) -> Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .context("cua-compositor response deadline expired")
}

struct Control {
    session: Arc<LinuxSession>,
    stream: UnixStream,
    deadline: Instant,
}

impl Control {
    fn open() -> Result<Self> {
        Self::connect(
            session::current(),
            crate::interaction::operation_deadline(TIMEOUT),
        )
    }

    fn connect(session: Arc<LinuxSession>, deadline: Instant) -> Result<Self> {
        let stream = session.connect_ipc(Compositor::Injected, remaining(deadline)?)?;
        Self::handshake(session, stream, deadline)
    }

    fn handshake(
        session: Arc<LinuxSession>,
        stream: UnixStream,
        deadline: Instant,
    ) -> Result<Self> {
        let control = Self {
            session,
            stream,
            deadline,
        };
        control.write(INJECT_PROTO_HELLO)?;
        parse_inject_hello(&control.reply()?)?;
        Ok(control)
    }

    // The v1 server reads into a 16 KiB line buffer. A complete line is
    // queued in one nonblocking send, including when inside Action::admit.
    fn write(&self, line: &str) -> Result<()> {
        remaining(self.deadline)?;
        anyhow::ensure!(
            line.len() + 1 < 16384 && !line.contains(['\r', '\n']),
            "invalid compositor command length or delimiter"
        );
        let message = format!("{line}\n");
        let sent = socket2::SockRef::from(&self.stream)
            .send_with_flags(message.as_bytes(), libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT)?;
        anyhow::ensure!(sent == message.len(), "incomplete compositor command");
        Ok(())
    }

    fn reply(&self) -> Result<String> {
        let (reply, fd) = recv_line(&self.stream, self.deadline)?;
        anyhow::ensure!(fd.is_none(), "unsolicited compositor descriptor");
        Ok(reply)
    }

    fn capture(&self, pid: u32) -> Result<(Image, OwnedFd)> {
        self.write(&format!("s {pid}"))?;
        let (line, fd) = recv_line(&self.stream, self.deadline)?;
        Ok((
            Image::parse(&line)?,
            fd.context("cua-compositor sent no window pixels")?,
        ))
    }
}

/// A button becomes our responsibility as soon as its press enters the
/// socket. A missing acknowledgement, caller timeout or rejected motion
/// must stop the batch while still allowing that button's release.
struct Batch {
    control: Control,
    releases: Vec<String>,
}
impl Batch {
    fn open() -> Result<Self> {
        Self::new(Control::open()?)
    }
    fn new(control: Control) -> Result<Self> {
        action::fence(&control.stream)?;
        Ok(Self {
            control,
            releases: Vec::new(),
        })
    }
    fn step(&self, line: &str) -> Result<()> {
        action::admit(|| self.control.write(line))??;
        parse_inject_reply(&self.control.reply()?)
    }
    fn send(&self, lines: &[String]) -> Result<()> {
        for line in lines {
            self.step(line)?;
        }
        Ok(())
    }
    fn press(&mut self, down: &str, up: String) -> Result<()> {
        action::admit(|| self.control.write(down))??;
        self.releases.push(up);
        parse_inject_reply(&self.control.reply()?)
    }
    fn release(&mut self) -> Result<()> {
        while let Some(line) = self.releases.last() {
            self.control.write(line)?;
            self.releases.pop();
            parse_inject_reply(&self.control.reply()?)?;
        }
        Ok(())
    }
    fn run(&mut self, send: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        let result = send(self).and_then(|()| self.release());
        if !self.releases.is_empty() {
            // The action may have shut down the old stream. Only release
            // still-held buttons, on the same attested compositor instance.
            let deadline = Instant::now() + Duration::from_millis(300);
            if let Ok(control) = Control::connect(self.control.session.clone(), deadline) {
                for up in self.releases.drain(..) {
                    if control.write(&up).is_ok() {
                        let _ = control.reply();
                    }
                }
            }
        }
        result
    }
    fn dispatch(mut self, send: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        Prepared::new(ActionTransport::LinuxCuaCompositorInject, move || {
            self.run(send)
        })
        .dispatch()?
        .finish_for(RequestedDelivery::Background)
        .map(|_| ())
    }
}

fn inject_send(lines: &[String]) -> Result<()> {
    Batch::open()?.dispatch(|batch| batch.send(lines))
}

fn encode(image: Image, fd: &OwnedFd) -> Result<Vec<u8>> {
    let file = std::fs::File::from(fd.try_clone()?);
    let len = image.byte_len()?;
    if (file.metadata()?.len() as usize) < len {
        bail!("cua-compositor window pixels are shorter than the reported size");
    }
    let pixels = unsafe { memmap2::MmapOptions::new().len(len).map(&file)? };
    cua_driver_core::image_utils::encode_bgra_to_png(&pixels, image.width, image.height)
}

/// The one process a window id was listed for, for callers that pass no pid.
fn unique_listed_pid(xid: u64, windows: &[crate::x11::WindowInfo]) -> Result<u32> {
    let mut pids = windows
        .iter()
        .filter(|window| window.xid == xid)
        .map(|window| window.pid.filter(|pid| *pid > 0));
    match (pids.next(), pids.next()) {
        (Some(Some(pid)), None) => Ok(pid),
        (None, _) => bail!("window {xid} is not listed"),
        (Some(None), None) => bail!("window {xid} is listed without a process"),
        (Some(_), Some(_)) => bail!("window {xid} is listed more than once"),
    }
}

/// Capture window `xid` of `pid` (or of the one process it was listed for),
/// whether or not another window covers it.
pub(super) fn capture(xid: u64, pid: Option<u32>) -> Result<Vec<u8>> {
    let pid = match pid {
        Some(pid) => pid,
        None => unique_listed_pid(xid, &crate::inventory::infos(None)?)?,
    };
    crate::inventory::exact(pid, xid)?;
    let (image, fd) = Control::open()?.capture(pid)?;
    encode(image, &fd)
}

/// Version banner exchanged at connect time: the client sends this line and the
/// compositor must echo it back verbatim to confirm both speak v1.
const INJECT_PROTO_HELLO: &str = "cua-inject v1";

/// The exact named keys the nested compositor's `k` command can emit — the
/// whitelist in `cua_key_named` (cua_compositor_patch.py). Compared
/// case-insensitively, matching the compositor's `strcasecmp`.
const INJECT_NAMED_KEYS: &[&str] = &[
    "enter",
    "return",
    "tab",
    "escape",
    "esc",
    "backspace",
    "space",
    "up",
    "down",
    "left",
    "right",
    "f1",
    "f2",
    "f3",
    "f4",
    "f5",
    "f6",
    "f7",
    "f8",
    "f9",
    "f10",
    "f11",
    "f12",
];

// A desktop key following bring_to_front needs the original surface. The
// private protocol targets processes, so do not infer a client from a label
// or carry it into a different generation of the session.
static FOCUSED: std::sync::Mutex<Option<crate::inventory::WindowBasis>> =
    std::sync::Mutex::new(None);

pub(crate) fn activate(
    permit: &crate::interaction::ForegroundPermit,
    pid: u32,
    id: u64,
) -> Result<()> {
    permit.check()?;
    let record = crate::inventory::exact(pid, id)?;
    let basis = record.basis().context("surface_identity_unproven")?;
    let control = Control::open()?;
    action::fence(&control.stream)?;
    action::activate(|| control.write(&format!("f {pid}")))??;
    parse_inject_reply(&control.reply()?)?;
    *FOCUSED.lock().unwrap_or_else(|e| e.into_inner()) = Some(basis);
    Ok(())
}

pub(super) fn focused_target() -> Result<(u32, u64)> {
    let target = (*FOCUSED.lock().unwrap_or_else(|e| e.into_inner()))
        .context("foreground_unavailable: call bring_to_front before desktop keyboard input")?;
    let live = crate::inventory::resolve(target.key, Some(target.owner.pid))?;
    anyhow::ensure!(live.basis() == Some(target), "window_identity_stale");
    Ok((target.owner.pid, target.key.id))
}

fn inject_scroll_axis(direction: &str) -> anyhow::Result<(u32, f64)> {
    match direction.to_ascii_lowercase().as_str() {
        "up" => Ok((0, -15.0)),
        "down" | "page" => Ok((0, 15.0)),
        "left" => Ok((1, -15.0)),
        "right" => Ok((1, 15.0)),
        _ => anyhow::bail!("unsupported cua-compositor scroll direction {direction:?}"),
    }
}

/// Desktop wheel lines for the nested compositor. The compositor hit-tests
/// the point against its scene, the same as a desktop click; AT-SPI has no
/// stacking order for this compositor, so the driver must not pick a window.
fn inject_scroll_desktop_lines(
    x: i32,
    y: i32,
    direction: &str,
    amount: u32,
) -> anyhow::Result<Vec<String>> {
    let (axis, value) = inject_scroll_axis(direction)?;
    Ok(vec![
        format!("e {x} {y} {axis} {value:.1}");
        amount.max(1) as usize
    ])
}

pub(super) fn scroll_desktop(x: i32, y: i32, direction: &str, amount: u32) -> anyhow::Result<()> {
    let lines = inject_scroll_desktop_lines(x, y, direction, amount)?;
    Batch::open()?.send(&lines)
}

/// Desktop drag lines for the nested compositor: move to `from`, press,
/// `steps` motions toward `to` ending on it, release there. The compositor
/// hit-tests the press like a desktop click and keeps the motions and the
/// release on the pressed surface.
fn inject_drag_desktop_lines(
    from: (i32, i32),
    to: (i32, i32),
    steps: u32,
    btn: u32,
) -> Vec<String> {
    let n = steps.clamp(1, MAX_DRAG_STEPS);
    let mut lines = vec![
        format!("n {} {}", from.0, from.1),
        format!("p {} {} {btn} 1", from.0, from.1),
    ];
    lines.extend((1..=n).map(|s| {
        let t = f64::from(s) / f64::from(n);
        let x = f64::from(from.0) + (f64::from(to.0) - f64::from(from.0)) * t;
        let y = f64::from(from.1) + (f64::from(to.1) - f64::from(from.1)) * t;
        format!("n {} {}", x.round() as i64, y.round() as i64)
    }));
    lines.push(format!("p {} {} {btn} 0", to.0, to.1));
    lines
}

/// Send [`inject_drag_desktop_lines`] spread over `duration_ms`. A failed
/// line after the press still sends the release, so no button stays held.
pub(super) fn drag_desktop(
    from: (i32, i32),
    to: (i32, i32),
    steps: u32,
    duration_ms: u64,
    btn: u32,
) -> anyhow::Result<()> {
    let lines = inject_drag_desktop_lines(from, to, steps, btn);
    let (release, lines) = lines.split_last().expect("a drag has a release line");
    let gap = Duration::from_millis(duration_ms / (lines.len() as u64).max(1));
    let mut batch = Batch::open()?;
    batch.step(&lines[0])?;
    crate::interaction::pause(gap);
    batch.run(|batch| {
        batch.press(&lines[1], release.clone())?;
        for line in &lines[2..] {
            crate::interaction::pause(gap);
            batch.step(line)?;
        }
        Ok(())
    })
}

pub(super) fn click_desktop(x: i32, y: i32, count: u32, button: u32) -> Result<()> {
    Batch::open()?.step(&format!("d {x} {y} {count} {button}"))
}

/// Reject any character the nested compositor cannot type before it reaches the
/// wire. The compositor's chartab (`cua_init_keymap`) only covers printable
/// ASCII (`0x20..=0x7E`) plus newline and tab; anything else — Unicode, other
/// control bytes — would be silently dropped, so fail loudly instead.
fn validate_injectable_text(text: &str) -> anyhow::Result<()> {
    for ch in text.chars() {
        let ok = ch == '\n' || ch == '\t' || (ch.is_ascii() && !ch.is_ascii_control());
        if !ok {
            anyhow::bail!(
                "cua-compositor cannot type {ch:?}: only printable ASCII plus newline and tab \
                 are supported in the v1 injection protocol"
            );
        }
    }
    Ok(())
}

/// Reject any key name outside the compositor's named-key whitelist before
/// sending. Mirrors `cua_key_named`; unsupported names must fail here rather
/// than being silently ignored by the compositor.
fn validate_injectable_key(key: &str) -> anyhow::Result<()> {
    let normalized = key.trim().to_ascii_lowercase();
    if INJECT_NAMED_KEYS.contains(&normalized.as_str()) {
        Ok(())
    } else {
        anyhow::bail!(
            "cua-compositor does not support key {key:?}; supported keys: {}",
            INJECT_NAMED_KEYS.join(", ")
        );
    }
}

fn validate_injectable_hotkey(keys: &[String]) -> anyhow::Result<(String, String)> {
    let (key, modifiers) = keys
        .split_last()
        .ok_or_else(|| anyhow::anyhow!("cua-compositor hotkey requires a non-modifier key"))?;
    let key = key.trim().to_ascii_lowercase();
    if !(key.len() == 1 && key.is_ascii()) && !INJECT_NAMED_KEYS.contains(&key.as_str()) {
        anyhow::bail!("cua-compositor does not support hotkey key {key:?}");
    }
    let mut normalized = Vec::with_capacity(modifiers.len());
    for modifier in modifiers {
        let modifier = modifier.trim().to_ascii_lowercase();
        let canonical = match modifier.as_str() {
            "ctrl" | "control" => "ctrl",
            "shift" => "shift",
            "alt" | "option" => "alt",
            "meta" | "super" | "win" | "cmd" => "meta",
            _ => anyhow::bail!("cua-compositor does not support modifier {modifier:?}"),
        };
        normalized.push(canonical);
    }
    if normalized.is_empty() {
        anyhow::bail!("cua-compositor hotkey requires at least one modifier");
    }
    Ok((normalized.join(","), key))
}

/// Interpret the compositor's handshake reply. Accepts only the verbatim v1
/// banner; a compositor `err ...` line or anything else is a protocol mismatch.
fn parse_inject_hello(line: &str) -> anyhow::Result<()> {
    let trimmed = line.trim();
    if trimmed == INJECT_PROTO_HELLO {
        Ok(())
    } else if let Some(reason) = trimmed.strip_prefix("err") {
        anyhow::bail!(
            "cua-compositor rejected the v1 handshake:{}",
            if reason.trim().is_empty() {
                String::new()
            } else {
                format!(" {}", reason.trim())
            }
        )
    } else {
        anyhow::bail!(
            "cua-compositor protocol mismatch: expected {INJECT_PROTO_HELLO:?}, got {trimmed:?}"
        )
    }
}

/// Interpret a single per-command acknowledgement line. `ok` succeeds; `err
/// <reason>` and any unrecognised line fail.
fn parse_inject_reply(line: &str) -> anyhow::Result<()> {
    let trimmed = line.trim();
    if trimmed == "ok" {
        Ok(())
    } else if let Some(reason) = trimmed.strip_prefix("err") {
        let reason = reason.trim();
        if reason.is_empty() {
            anyhow::bail!("cua-compositor rejected the command");
        }
        anyhow::bail!("cua-compositor rejected the command: {reason}")
    } else {
        anyhow::bail!("unexpected cua-compositor response: {trimmed:?}")
    }
}

/// One `g <pid>` reply from the nested compositor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InjectGeometry {
    /// Rebases AT-SPI `Window` coordinates into output coordinates.
    pub(crate) accessibility_offset: (i32, i32),
    /// Top-left of the window's root surface in the output.
    pub(crate) origin: (i32, i32),
    /// The xdg window geometry size. GTK's AT-SPI frame also counts its
    /// client-side shadow, so only this size matches the captured window.
    /// Compositor builds that predate it omit it.
    size: Option<(u32, u32)>,
}

fn parse_inject_geometry(line: &str) -> anyhow::Result<InjectGeometry> {
    let fields = line.split_whitespace().collect::<Vec<_>>();
    if fields.first() == Some(&"geometry") && matches!(fields.len(), 5 | 7) {
        let size = match fields.get(5..7) {
            Some([width, height]) => {
                let size: (u32, u32) = (width.parse()?, height.parse()?);
                anyhow::ensure!(
                    size.0 > 0 && size.1 > 0,
                    "cua-compositor reported an empty window geometry"
                );
                Some(size)
            }
            _ => None,
        };
        return Ok(InjectGeometry {
            accessibility_offset: (fields[1].parse()?, fields[2].parse()?),
            origin: (fields[3].parse()?, fields[4].parse()?),
            size,
        });
    }
    if let Some(reason) = line.trim().strip_prefix("err") {
        anyhow::bail!("cua-compositor geometry query failed: {}", reason.trim());
    }
    anyhow::bail!(
        "unexpected cua-compositor geometry response: {:?}",
        line.trim()
    )
}

pub(crate) fn geometry(pid: u32) -> Option<InjectGeometry> {
    if pid == 0 {
        return None;
    }
    let control = Control::open().ok()?;
    control.write(&format!("g {pid}")).ok()?;
    parse_inject_geometry(&control.reply().ok()?).ok()
}

/// Replace an AT-SPI window rectangle with the one the nested compositor
/// places and captures.
pub(crate) fn apply_geometry(window: &mut WindowInfo, geometry: InjectGeometry) {
    (window.x, window.y) = geometry.origin;
    if let Some((width, height)) = geometry.size {
        window.width = width;
        window.height = height;
    }
}

fn to_hex(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02x}")).collect()
}

/// The private compositor accepts only a unique, live client for this PID.
pub(crate) fn target_for_window(window_id: u64) -> anyhow::Result<String> {
    target_for_window_with_pid(window_id, None)
}

fn target_for_window_with_pid(window_id: u64, target_pid: Option<u32>) -> anyhow::Result<String> {
    let target =
        crate::inventory::resolve(crate::inventory::WindowKey::current(window_id), target_pid)?;
    anyhow::ensure!(
        target.provider == crate::inventory::Provider::Injected,
        "not an injected window"
    );
    let owner = target.require_exact()?;
    Ok(inject_client(owner.pid, target_pid.is_some()))
}

/// A root selector allows the private compositor to check a browser client
/// which belongs to a renderer child of the owner process.
fn inject_client(pid: u32, root: bool) -> String {
    let selector = if root { "root" } else { "pid" };
    format!("{selector}:{pid}")
}

pub(crate) fn type_text(target_pid: u32, window_id: u64, text: &str) -> anyhow::Result<()> {
    validate_injectable_text(text)?;
    let app = target_for_window_with_pid(window_id, Some(target_pid))?;
    inject_send(&[format!("t {app} {}", to_hex(text))])
}

/// Focus-free named-key press into the window's surface. Rejects any key
/// outside the compositor's whitelist before touching the socket.
pub(crate) fn press_key(target_pid: u32, window_id: u64, key: &str) -> anyhow::Result<()> {
    validate_injectable_key(key)?;
    let app = target_for_window_with_pid(window_id, Some(target_pid))?;
    inject_send(&[format!("k {app} {}", key.trim())])
}

/// Focus-free modifier chord into the target surface.
pub(crate) fn hotkey(target_pid: u32, window_id: u64, keys: &[String]) -> anyhow::Result<()> {
    let (modifiers, key) = validate_injectable_hotkey(keys)?;
    let app = target_for_window_with_pid(window_id, Some(target_pid))?;
    inject_send(&[format!("h {app} {modifiers} {key}")])
}

/// Focus-free wheel/axis input at one target-local point.
pub(crate) fn scroll(
    target_pid: u32,
    window_id: u64,
    x: f64,
    y: f64,
    direction: &str,
    amount: u32,
) -> anyhow::Result<()> {
    let app = target_for_window_with_pid(window_id, Some(target_pid))?;
    let (axis, value) = inject_scroll_axis(direction)?;
    let mut lines = vec![format!("m {app} 0 {x:.1} {y:.1}")];
    lines.extend((0..amount.max(1)).map(|_| format!("a {app} 0 {axis} {value:.1}")));
    inject_send(&lines)
}

/// Focus-free click into the window's surface via the nested cua-compositor.
/// Coordinates are window-local, matching the rest of the inject protocol.
pub(crate) fn click(
    target_pid: u32,
    window_id: u64,
    x: f64,
    y: f64,
    count: u32,
    button: u8,
) -> anyhow::Result<()> {
    let app = target_for_window_with_pid(window_id, Some(target_pid))?;
    let btn = evdev_pointer_button(button);
    let n = count.max(1);
    let batch = Batch::open()?;
    let motion = format!("m {app} 0 {x:.1} {y:.1}");
    batch.dispatch(|batch| {
        for _ in 0..n {
            batch.step(&motion)?;
            batch.press(&format!("b {app} 0 {btn} 1"), format!("b {app} 0 {btn} 0"))?;
            batch.release()?;
        }
        Ok(())
    })
}

/// A single pointer drag for `parallel_drags`: window-local waypoints,
/// driven by cursor `idx` so several run concurrently on one window.
pub(crate) struct InjectDrag {
    pub app_id: String,
    pub idx: usize,
    pub x_button: u32,
    pub path: Vec<(f64, f64)>,
    pub steps: usize,
}

fn resample(path: &[(f64, f64)], steps: usize) -> Vec<(f64, f64)> {
    if path.len() < 2 || steps == 0 {
        return path.to_vec();
    }
    let seglen: Vec<f64> = path
        .windows(2)
        .map(|w| ((w[1].0 - w[0].0).powi(2) + (w[1].1 - w[0].1).powi(2)).sqrt())
        .collect();
    let total: f64 = seglen.iter().sum();
    if total == 0.0 {
        return vec![path[0]; steps + 1];
    }
    let mut out = Vec::with_capacity(steps + 1);
    for s in 0..=steps {
        let target = total * (s as f64) / (steps as f64);
        let mut acc = 0.0;
        let mut pt = path[path.len() - 1];
        for (i, &l) in seglen.iter().enumerate() {
            if acc + l >= target || i == seglen.len() - 1 {
                let f = if l > 0.0 { (target - acc) / l } else { 0.0 };
                pt = (
                    path[i].0 + (path[i + 1].0 - path[i].0) * f,
                    path[i].1 + (path[i + 1].1 - path[i].1) * f,
                );
                break;
            }
            acc += l;
        }
        out.push(pt);
    }
    out
}

/// Run N pointer drags concurrently on their target windows: each cursor presses
/// at its start, glides through its (interleaved) waypoints, and releases. This
/// is true multi-cursor — each `idx` is an independent cursor in the compositor.
pub(crate) fn parallel_drags(drags: &[InjectDrag]) -> anyhow::Result<()> {
    if drags.is_empty() {
        return Ok(());
    }
    anyhow::ensure!(
        drags.len() <= 64 && drags.iter().all(|d| d.idx < 64 && d.path.len() >= 2),
        "invalid compositor drag batch"
    );
    let resampled: Vec<Vec<(f64, f64)>> = drags
        .iter()
        .map(|d| resample(&d.path, d.steps.max(1)))
        .collect();
    let max_steps = resampled.iter().map(|p| p.len()).max().unwrap_or(0);
    let buttons = drags
        .iter()
        .map(|d| Ok(evdev_pointer_button(d.x_button.try_into()?)))
        .collect::<Result<Vec<_>>>()?;
    Batch::open()?.dispatch(|batch| {
        for ((d, pts), button) in drags.iter().zip(&resampled).zip(buttons) {
            let (x, y) = pts[0];
            batch.step(&format!("m {} {} {x:.1} {y:.1}", d.app_id, d.idx))?;
            let button = format!("b {} {} {button}", d.app_id, d.idx);
            batch.press(&format!("{button} 1"), format!("{button} 0"))?;
        }
        for step in 1..max_steps {
            for (d, pts) in drags.iter().zip(&resampled) {
                let (x, y) = pts[step.min(pts.len() - 1)];
                batch.step(&format!("m {} {} {x:.1} {y:.1}", d.app_id, d.idx))?;
            }
        }
        Ok(())
    })
}

/// Focus-free single drag using the same per-surface path as parallel drags.
pub(crate) fn drag(
    target_pid: u32,
    window_id: u64,
    from: (f64, f64),
    to: (f64, f64),
    steps: usize,
    x_button: u32,
) -> anyhow::Result<()> {
    let app_id = target_for_window_with_pid(window_id, Some(target_pid))?;
    parallel_drags(&[InjectDrag {
        app_id,
        idx: 0,
        x_button,
        path: vec![from, to],
        steps,
    }])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    #[test]
    fn injector_never_accepts_an_arbitrary_pid_or_application_label() {
        assert_eq!(inject_client(123, true), "root:123");
        assert_eq!(inject_client(123, false), "pid:123");
        assert!(target_for_window_with_pid(0, Some(123)).is_err());
    }

    #[test]
    fn injectable_text_accepts_printable_ascii_newline_and_tab() {
        validate_injectable_text("Hello, World! 123 @#$%\t\n").expect("printable ASCII is typable");
        // The full printable ASCII span the compositor chartab covers.
        let printable: String = (0x20u8..=0x7e).map(|b| b as char).collect();
        validate_injectable_text(&printable).expect("every printable ASCII byte is typable");
    }

    #[test]
    fn injectable_text_rejects_unicode_and_other_controls() {
        for bad in [
            "café",
            "emoji 😀",
            "bell\u{07}",
            "null\u{00}",
            "delete\u{7f}",
            "cr\r",
        ] {
            assert!(
                validate_injectable_text(bad).is_err(),
                "{bad:?} must be rejected before it reaches the compositor"
            );
        }
    }

    #[test]
    fn injectable_key_accepts_whitelist_case_insensitively() {
        for good in [
            "enter", "Enter", "RETURN", "tab", "Escape", "esc", "space", "up", "Left", "f1", "F12",
        ] {
            validate_injectable_key(good).unwrap_or_else(|e| panic!("{good:?} should pass: {e}"));
        }
    }

    #[test]
    fn injectable_key_rejects_unsupported_names() {
        for bad in ["f13", "ctrl", "a", "delete", "home", "pageup", ""] {
            assert!(
                validate_injectable_key(bad).is_err(),
                "{bad:?} is not in the compositor whitelist"
            );
        }
    }

    #[test]
    fn injectable_hotkey_normalizes_supported_chords() {
        let keys = vec!["control".to_owned(), "SHIFT".to_owned(), "7".to_owned()];
        assert_eq!(
            validate_injectable_hotkey(&keys).expect("supported chord"),
            ("ctrl,shift".to_owned(), "7".to_owned())
        );
        assert!(validate_injectable_hotkey(&["7".to_owned()]).is_err());
        assert!(validate_injectable_hotkey(&["hyper".to_owned(), "k".to_owned()]).is_err());
    }

    #[test]
    fn compositor_geometry_replaces_the_shadowed_accessibility_frame() {
        // GTK3's accessible frame on cua-compositor counts its 26x23 px
        // client-side shadow; the compositor places and captures 560x757.
        let mut window = WindowInfo {
            xid: 1,
            pid: Some(7),
            app_name: "main.py".into(),
            title: "CuaTestHarness GTK3".into(),
            is_on_screen: true,
            z_index: None,
            x: 0,
            y: 0,
            width: 612,
            height: 809,
        };
        let reply = parse_inject_geometry("geometry -26 -23 0 0 560 757").unwrap();
        apply_geometry(&mut window, reply);
        assert_eq!(
            (window.x, window.y, window.width, window.height),
            (0, 0, 560, 757)
        );

        let older = parse_inject_geometry("geometry -26 -23 40 50").unwrap();
        apply_geometry(&mut window, older);
        assert_eq!(
            (window.x, window.y, window.width, window.height),
            (40, 50, 560, 757)
        );
    }

    #[test]
    fn desktop_drag_sends_press_motions_and_release_at_the_endpoints() {
        assert_eq!(
            inject_drag_desktop_lines((10, 20), (50, -20), 4, 272),
            vec![
                "n 10 20",
                "p 10 20 272 1",
                "n 20 10",
                "n 30 0",
                "n 40 -10",
                "n 50 -20",
                "p 50 -20 272 0",
            ]
        );
        // Zero steps still reaches the endpoint before the release.
        assert_eq!(
            inject_drag_desktop_lines((1, 2), (3, 4), 0, 273),
            vec!["n 1 2", "p 1 2 273 1", "n 3 4", "p 3 4 273 0"]
        );
    }

    #[test]
    fn desktop_scroll_sends_one_compositor_hit_tested_wheel_line_per_tick() {
        assert_eq!(
            inject_scroll_desktop_lines(118, 740, "down", 3).unwrap(),
            vec!["e 118 740 0 15.0"; 3]
        );
        assert_eq!(
            inject_scroll_desktop_lines(5, 6, "LEFT", 0).unwrap(),
            vec!["e 5 6 1 -15.0"]
        );
        assert_eq!(
            inject_scroll_desktop_lines(5, 6, "up", 1).unwrap(),
            vec!["e 5 6 0 -15.0"]
        );
        assert_eq!(
            inject_scroll_desktop_lines(5, 6, "diagonal", 1)
                .unwrap_err()
                .to_string(),
            "unsupported cua-compositor scroll direction \"diagonal\""
        );
    }

    #[test]
    fn hello_reply_parses_exact_banner_and_rejects_mismatch() {
        parse_inject_hello("cua-inject v1\n").expect("verbatim banner is accepted");
        parse_inject_hello("  cua-inject v1  ").expect("surrounding whitespace is tolerated");
        assert!(parse_inject_hello("cua-inject v2").is_err());
        assert!(parse_inject_hello("err unsupported-version").is_err());
        assert!(parse_inject_hello("garbage").is_err());
    }

    #[test]
    fn command_reply_parses_ok_and_surfaces_error_reason() {
        parse_inject_reply("ok\n").expect("ok is success");
        parse_inject_reply("ok").expect("ok without newline is success");
        let err = parse_inject_reply("err ambiguous-app-id\n").unwrap_err();
        assert!(err.to_string().contains("ambiguous-app-id"));
        assert!(parse_inject_reply("err").is_err());
        assert!(parse_inject_reply("maybe").is_err());
    }

    #[test]
    fn geometry_reply_is_strict_and_signed() {
        assert_eq!(
            parse_inject_geometry("geometry -4 23 10 20\n").unwrap(),
            InjectGeometry {
                accessibility_offset: (-4, 23),
                origin: (10, 20),
                size: None,
            }
        );
        assert_eq!(
            parse_inject_geometry("geometry -26 -23 0 0 560 757").unwrap(),
            InjectGeometry {
                accessibility_offset: (-26, -23),
                origin: (0, 0),
                size: Some((560, 757)),
            }
        );
        assert!(parse_inject_geometry("geometry 1").is_err());
        assert!(parse_inject_geometry("geometry -26 -23 0 0 560").is_err());
        assert!(parse_inject_geometry("geometry -26 -23 0 0 0 757").is_err());
        assert!(parse_inject_geometry("geometry -26 -23 0 0 -560 757").is_err());
        assert!(parse_inject_geometry("err target-not-found").is_err());
        assert!(parse_inject_geometry("ok").is_err());
    }

    fn peer_acknowledges_one(
        response: &'static str,
        abandon: Option<Arc<action::Action>>,
    ) -> (UnixStream, std::thread::JoinHandle<String>) {
        let (client, server) = UnixStream::pair().unwrap();
        let peer = std::thread::spawn(move || {
            server
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(&server);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line.trim(), INJECT_PROTO_HELLO);
            writeln!(&server, "{INJECT_PROTO_HELLO}").unwrap();
            line.clear();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line, "first\n");
            if let Some(action) = abandon {
                action.abandon();
            } else {
                writeln!(&server, "{response}").unwrap();
            }
            line.clear();
            reader.read_line(&mut line).unwrap();
            line
        });
        (client, peer)
    }

    #[test]
    fn rejection_or_cancellation_ends_the_batch_after_the_first_write() {
        for cancel in [false, true] {
            let action = action::Action::new(TIMEOUT);
            let _bound = action::bind(action.clone());
            let (client, peer) =
                peer_acknowledges_one("err target-not-found", cancel.then_some(action.clone()));
            let control =
                Control::handshake(session::current(), client, Instant::now() + TIMEOUT).unwrap();
            let result = Batch::new(control)
                .unwrap()
                .dispatch(|batch| batch.send(&["first".into(), "second".into()]));
            let error = result.unwrap_err();
            let unknown = error
                .downcast_ref::<crate::interaction::DeliveryUnknown>()
                .unwrap();
            assert_eq!(unknown.0, ActionTransport::LinuxCuaCompositorInject);
            if !cancel {
                assert!(error.to_string().contains("target-not-found"));
            }
            drop(_bound);
            drop(action);
            assert_eq!(peer.join().unwrap(), "");
        }
    }

    #[test]
    fn an_expired_banner_does_not_authorize_a_command() {
        let (client, mut server) = UnixStream::pair().unwrap();
        server.write_all(b"cua-inject v1\n").unwrap();
        assert!(Control::handshake(session::current(), client, Instant::now()).is_err());
    }

    #[test]
    fn parses_the_image_size_and_names_refusals() {
        assert_eq!(
            Image::parse("image 560 757\n").unwrap(),
            Image {
                width: 560,
                height: 757
            }
        );
        let refused = Image::parse("err ambiguous-pid").unwrap_err();
        assert!(refused.to_string().contains("ambiguous-pid"), "{refused}");
        for line in [
            "ok",
            "image 560",
            "image 560 757 1",
            "image -1 757",
            "image 0 757",
            "image 560 0",
            "capture 0 0 560 757 1280 1024 7",
        ] {
            assert!(Image::parse(line).is_err(), "accepted {line:?}");
        }
    }

    #[test]
    fn an_id_only_capture_needs_one_listed_process() {
        let window = |xid, pid| crate::x11::WindowInfo {
            xid,
            pid,
            app_name: String::new(),
            title: String::new(),
            is_on_screen: true,
            z_index: None,
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        assert_eq!(
            unique_listed_pid(9, &[window(8, Some(3)), window(9, Some(4))]).unwrap(),
            4
        );
        assert!(unique_listed_pid(9, &[window(8, Some(3))]).is_err());
        assert!(unique_listed_pid(9, &[window(9, None)]).is_err());
        assert!(unique_listed_pid(9, &[window(9, Some(0))]).is_err());
        assert!(unique_listed_pid(9, &[window(9, Some(3)), window(9, Some(4))]).is_err());
    }

    /// Plays the compositor's side of one `s` request: echo the handshake,
    /// then send `reply` with `pixels` (if any) as SCM_RIGHTS.
    fn compositor(
        server: UnixStream,
        reply: &'static str,
        pixels: Option<Vec<u8>>,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let mut reader = BufReader::new(server.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            writeln!(&server, "{}", line.trim()).unwrap();
            line.clear();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line.trim(), "s 42");
            let Some(pixels) = pixels else {
                writeln!(&server, "{reply}").unwrap();
                return;
            };
            let mut memfd = tempfile::tempfile().unwrap();
            memfd.write_all(&pixels).unwrap();
            let fd = memfd.as_raw_fd();
            let payload = format!("{reply}\n");
            let iov = libc::iovec {
                iov_base: payload.as_ptr() as *mut _,
                iov_len: payload.len(),
            };
            let mut control = [0usize; 16];
            let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
            message.msg_iov = &iov as *const _ as *mut _;
            message.msg_iovlen = 1;
            message.msg_control = control.as_mut_ptr().cast();
            message.msg_controllen =
                unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) } as _;
            unsafe {
                let header = libc::CMSG_FIRSTHDR(&message);
                (*header).cmsg_level = libc::SOL_SOCKET;
                (*header).cmsg_type = libc::SCM_RIGHTS;
                (*header).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
                libc::CMSG_DATA(header).cast::<RawFd>().write_unaligned(fd);
                assert!(libc::sendmsg(server.as_raw_fd(), &message, 0) > 0);
            }
        })
    }

    fn request(client: UnixStream) -> Result<(Image, OwnedFd)> {
        Control::handshake(session::current(), client, Instant::now() + TIMEOUT)?.capture(42)
    }

    #[test]
    fn decodes_the_window_pixels_the_compositor_sends() {
        // Two pixels, B,G,R,A in memory: opaque red, then opaque blue.
        let (client, server) = UnixStream::pair().unwrap();
        let peer = compositor(
            server,
            "image 2 1",
            Some(vec![0, 0, 255, 255, 255, 0, 0, 255]),
        );
        let (image, fd) = request(client).unwrap();
        peer.join().unwrap();
        let png = encode(image, &fd).unwrap();
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), (2, 1));
        assert_eq!(decoded.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(decoded.get_pixel(1, 0).0, [0, 0, 255, 255]);
    }

    #[test]
    fn surfaces_the_compositor_refusal() {
        let (client, server) = UnixStream::pair().unwrap();
        let peer = compositor(server, "err unmapped-target", None);
        let error = request(client).unwrap_err();
        peer.join().unwrap();
        assert!(error.to_string().contains("unmapped-target"), "{error}");
    }

    #[test]
    fn refuses_a_reply_without_pixels() {
        let (client, server) = UnixStream::pair().unwrap();
        let peer = compositor(server, "image 2 1", None);
        let error = request(client).unwrap_err();
        peer.join().unwrap();
        assert!(error.to_string().contains("no window pixels"), "{error}");
    }

    #[test]
    fn refuses_pixels_shorter_than_the_reported_size() {
        let (client, server) = UnixStream::pair().unwrap();
        let peer = compositor(server, "image 2 2", Some(vec![0; 8]));
        let (image, fd) = request(client).unwrap();
        peer.join().unwrap();
        let error = encode(image, &fd).unwrap_err();
        assert!(error.to_string().contains("shorter"), "{error}");
    }
}

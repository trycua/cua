// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The nested cua-compositor's control socket: input addressed to one surface
//! without moving focus.

use super::capture::surface_identity_unproven;
use super::compositor::WaylandCompositor;
use super::compositor_peer;
use super::identity::{identity_for, ToplevelIdentity};
use super::keyboard_route::{Keyboard, KeyboardVia};
use super::pointer::{evdev_pointer_button, MAX_DRAG_STEPS};
use super::windows::app_id_for_window;
use crate::input::Request;
use crate::routes::Outcome;
use crate::x11::WindowInfo;
use anyhow::Context as _;
use cua_driver_core::drag_path::DragPath;
use cua_driver_core::image_utils::CapturedImage;
use std::time::Duration;

// ── Nested cua-compositor injection ────────────────────────────────────────
//
// When cua-driver's nested compositor is `cua-compositor` (our patched wlroots,
// see nix/cua-driver/compositor/), it exposes a line-protocol control socket at
// $CUA_INJECT_SOCKET for what stock Wayland forbids: focus-FREE per-surface
// keyboard injection and MULTI-cursor pointer injection, routed by stable PID
// when available and xdg app_id only as a fallback. These helpers speak that
// protocol.
//
// The protocol is a simple line-based v1 exchange with per-command
// acknowledgement: the client sends `INJECT_PROTO_HELLO` and the compositor
// echoes it (or replies `err ...`), then every command line is answered by
// exactly one `ok` / `err <reason>` line. The client fails on a protocol
// mismatch, a read timeout, an EOF, or any compositor error line — an
// acknowledgement is transport evidence only, not proof the target changed.

/// Version banner exchanged at connect time: the client sends this line and the
/// compositor must echo it back verbatim to confirm both speak v1.
pub(super) const INJECT_PROTO_HELLO: &str = "cua-inject v1";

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

/// The control socket path, when running against the nested cua-compositor.
pub fn inject_socket_path() -> Option<String> {
    std::env::var("CUA_INJECT_SOCKET")
        .ok()
        .filter(|s| !s.is_empty())
}

/// True when input should be routed through the nested cua-compositor's control
/// socket (focus-free / multi-cursor) rather than wtype / virtual-pointer.
pub fn is_inject_mode() -> bool {
    inject_socket_path().is_some()
}

/// Desktop input follows the nested compositor's current keyboard focus.
/// `q` reports the focused client's PID even when the queried PID is absent.
pub(super) fn inject_focused_pid(req: Request<'_>) -> anyhow::Result<u32> {
    use anyhow::Context as _;
    if let Some(target) = req.target {
        return Ok(target.pid);
    }
    InjectSocket::open(req)?
        .request("q 0")?
        .strip_prefix("state ")
        .and_then(|line| line.split_once(' '))
        .and_then(|(pid, _)| pid.parse::<u32>().ok())
        .filter(|pid| (1..=i32::MAX as u32).contains(pid))
        .context("foreground_unavailable: cua-compositor has no focused client")
}

fn inject_scroll_axis(direction: &str) -> anyhow::Result<(u32, f64)> {
    if direction.eq_ignore_ascii_case("page") {
        return inject_scroll_axis("down");
    }
    let (axis, sign) = super::pointer::wheel(direction).map_err(|_| {
        anyhow::anyhow!("unsupported cua-compositor scroll direction {direction:?}")
    })?;
    Ok((u32::from(axis), f64::from(sign) * 15.0))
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

pub(super) fn inject_scroll_desktop(
    req: Request<'_>,
    x: i32,
    y: i32,
    direction: &str,
    amount: u32,
) -> anyhow::Result<()> {
    inject_send(req, &inject_scroll_desktop_lines(x, y, direction, amount)?)
}

/// Desktop drag lines for the nested compositor: move to the first waypoint,
/// press, drag continuously through every waypoint ending on the last, release
/// there. The compositor hit-tests the press like a desktop click and keeps the
/// motions and the release on the pressed surface.
fn inject_drag_desktop_lines(waypoints: &[(i32, i32)], steps: u32, btn: u32) -> Vec<String> {
    let exact = |(x, y): (i32, i32)| (f64::from(x), f64::from(y));
    let steps = steps.clamp(1, MAX_DRAG_STEPS) as usize;
    let path = DragPath::through(waypoints.iter().copied().map(exact).collect(), steps);
    let from = (path.start().0.round() as i64, path.start().1.round() as i64);
    let to = (path.end().0.round() as i64, path.end().1.round() as i64);
    let mut lines = vec![
        format!("n {} {}", from.0, from.1),
        format!("p {} {} {btn} 1", from.0, from.1),
    ];
    lines.extend(
        path.points()
            .map(|(x, y)| format!("n {} {}", x.round() as i64, y.round() as i64)),
    );
    lines.push(format!("p {} {} {btn} 0", to.0, to.1));
    lines
}

/// Send [`inject_drag_desktop_lines`] spread over `duration_ms`. A failed
/// line after the press still sends the release, so no button stays held.
pub(super) fn inject_drag_desktop(
    req: Request<'_>,
    waypoints: &[(i32, i32)],
    steps: u32,
    duration_ms: u64,
    btn: u32,
) -> anyhow::Result<()> {
    let lines = inject_drag_desktop_lines(waypoints, steps, btn);
    let [start, press, motions @ .., release] = lines.as_slice() else {
        unreachable!()
    };
    let gap = std::time::Duration::from_millis(duration_ms / (lines.len() - 1) as u64);
    InjectSocket::open(req)?.gesture(|socket| {
        socket.end = req.deadline(
            std::time::Duration::from_millis(duration_ms) + std::time::Duration::from_secs(5),
        );
        socket.send(start)?;
        req.pause(gap);
        socket.press(press, release.clone())?;
        req.pause(gap);
        for motion in motions {
            socket.send(motion)?;
            req.pause(gap);
        }
        Ok(())
    })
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
pub(super) fn parse_inject_hello(line: &str) -> anyhow::Result<()> {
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

/// Read one newline-terminated response line, mapping timeout and EOF to clear
/// errors so the caller never blocks forever on an unresponsive compositor.
fn read_inject_line(reader: &mut impl std::io::BufRead) -> anyhow::Result<String> {
    let mut line = String::new();
    let n = reader.read_line(&mut line).map_err(|e| {
        if matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ) {
            anyhow::anyhow!("cua-compositor did not respond within the timeout")
        } else {
            anyhow::anyhow!("cua-compositor read failed: {e}")
        }
    })?;
    if n == 0 {
        anyhow::bail!("cua-compositor closed the connection before responding");
    }
    Ok(line)
}

/// One v1 conversation. Check each acknowledgement before sending another
/// event, and keep only the releases for presses already put on this socket.
struct InjectSocket<'a> {
    req: Request<'a>,
    path: String,
    held: std::collections::VecDeque<String>,
    reader: std::io::BufReader<std::os::unix::net::UnixStream>,
    end: std::time::Instant,
}

impl<'a> InjectSocket<'a> {
    fn open(req: Request<'a>) -> anyhow::Result<Self> {
        let path =
            inject_socket_path().ok_or_else(|| anyhow::anyhow!("CUA_INJECT_SOCKET not set"))?;
        Self::connect(req, path)
    }

    fn connect(req: Request<'a>, path: String) -> anyhow::Result<Self> {
        // The nested compositor may still be starting.
        let by = req.deadline(std::time::Duration::from_secs(3));
        loop {
            if req.action.is_some_and(|action| action.is_abandoned()) {
                anyhow::bail!("input cancelled before connecting to the compositor");
            }
            match compositor_peer::connect_unix(
                path.as_ref(),
                by.saturating_duration_since(std::time::Instant::now()),
            ) {
                Ok(stream) => {
                    req.fence(&stream)?;
                    let mut socket = Self {
                        req,
                        path,
                        held: Default::default(),
                        reader: std::io::BufReader::new(stream),
                        end: req.deadline(std::time::Duration::from_secs(5)),
                    };
                    socket.handshake()?;
                    return Ok(socket);
                }
                Err(_) if std::time::Instant::now() < by => {
                    req.pause(std::time::Duration::from_millis(50))
                }
                Err(_) => anyhow::bail!("could not connect to inject socket {path}"),
            }
        }
    }

    fn handshake(&mut self) -> anyhow::Result<()> {
        self.write(INJECT_PROTO_HELLO)?;
        parse_inject_hello(&self.reply()?)
    }

    fn remaining(&self) -> anyhow::Result<std::time::Duration> {
        let remaining = self
            .end
            .saturating_duration_since(std::time::Instant::now());
        anyhow::ensure!(
            !remaining.is_zero(),
            "cua-compositor did not respond within the timeout"
        );
        Ok(remaining)
    }

    fn write(&self, line: &str) -> anyhow::Result<()> {
        use std::io::Write;
        let mut stream = self.reader.get_ref();
        stream.set_write_timeout(Some(self.remaining()?))?;
        writeln!(stream, "{line}")?;
        Ok(())
    }

    fn reply(&mut self) -> anyhow::Result<String> {
        self.reader
            .get_ref()
            .set_read_timeout(Some(self.remaining()?))?;
        read_inject_line(&mut self.reader)
    }

    fn request(&mut self, line: &str) -> anyhow::Result<String> {
        self.req.admit(|| self.write(line))??;
        self.reply()
    }

    fn send(&mut self, line: &str) -> anyhow::Result<()> {
        parse_inject_reply(&self.request(line)?)
    }

    fn press(&mut self, down: &str, release: String) -> anyhow::Result<()> {
        self.req.admit(|| self.write(down))??;
        // The press may have landed even if its acknowledgement never arrives.
        self.held.push_back(release);
        let reply = self.reply()?;
        if reply.starts_with("err ") {
            self.held.pop_back();
        }
        parse_inject_reply(&reply)
    }

    fn release(&mut self) -> anyhow::Result<()> {
        while let Some(line) = self.held.front() {
            self.write(line)?;
            self.held.pop_front();
            parse_inject_reply(&self.reply()?)?;
        }
        Ok(())
    }

    fn gesture(mut self, run: impl FnOnce(&mut Self) -> anyhow::Result<()>) -> anyhow::Result<()> {
        let result = run(&mut self).and_then(|()| self.release());
        // Abandonment shuts down the fenced socket. A fresh connection can
        // send only the button-ups not yet written, never retry the gesture.
        if !self.held.is_empty() {
            if let Err(error) = self.finish_releases() {
                tracing::warn!(%error, "could not release injected buttons");
            }
        }
        result
    }

    fn finish_releases(&mut self) -> anyhow::Result<()> {
        self.end =
            std::time::Instant::now() + cua_driver_core::desktop_state::foreground::CLEANUP_CAP;
        use std::os::fd::AsRawFd as _;
        let cleanup = compositor_peer::connect_unix(self.path.as_ref(), self.remaining()?)?;
        anyhow::ensure!(
            compositor_peer::peer_pid(self.reader.get_ref().as_raw_fd())?
                == compositor_peer::peer_pid(cleanup.as_raw_fd())?,
            "compositor changed during button release"
        );
        self.reader = std::io::BufReader::new(cleanup);
        self.handshake()?;
        self.release()
    }
}

pub(super) fn inject_send(req: Request<'_>, lines: &[String]) -> anyhow::Result<()> {
    let mut socket = InjectSocket::open(req)?;
    lines.iter().try_for_each(|line| socket.send(line))
}

/// One `g <pid>` reply from the nested compositor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct InjectGeometry {
    /// Rebases AT-SPI `Window` coordinates into output coordinates.
    accessibility_offset: (i32, i32),
    /// Top-left of the window's root surface in the output.
    origin: (i32, i32),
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

pub(super) fn inject_geometry(pid: u32) -> Option<InjectGeometry> {
    if !is_inject_mode() || pid == 0 {
        return None;
    }
    let reply = InjectSocket::open(Request::default())
        .ok()?
        .request(&format!("g {pid}"))
        .ok()?;
    parse_inject_geometry(&reply).ok()
}

/// Return the offset that rebases native Wayland accessibility coordinates into
/// the nested compositor's root-surface/output coordinate space.
pub fn inject_accessibility_offset(pid: u32) -> Option<(i32, i32)> {
    inject_geometry(pid).map(|geometry| geometry.accessibility_offset)
}

/// Replace an AT-SPI window rectangle with the one the nested compositor
/// places and captures.
pub(super) fn apply_inject_geometry(window: &mut WindowInfo, geometry: InjectGeometry) {
    (window.x, window.y) = geometry.origin;
    if let Some((width, height)) = geometry.size {
        window.width = width;
        window.height = height;
    }
}

fn to_hex(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02x}")).collect()
}

/// Sentinel error when a window_id has no registered cua-compositor identity.
fn no_app_id(window_id: u64) -> anyhow::Error {
    anyhow::anyhow!(
        "no known cua-compositor app_id for window {window_id}; call list_windows first so its \
         Wayland identity is registered"
    )
}

// A Chromium renderer may own the toplevel. The compositor verifies
// the PID or descendant against the client before delivering input.
fn inject_app(pid: u32) -> anyhow::Result<String> {
    anyhow::ensure!(pid > 0, "cua-compositor target pid must be positive");
    Ok(format!("root:{pid}"))
}

/// Resolve the strongest target token understood by the private nested
/// compositor. AT-SPI window IDs are synthetic on Wayland, but its process ID
/// is the same credential the compositor observes on the owning wl_client.
/// Fall back to app_id for clients whose accessibility metadata has no PID.
pub(crate) fn inject_target_for_window(
    window_id: u64,
    atspi: &[WindowInfo],
) -> anyhow::Result<String> {
    let direct_pid = atspi
        .iter()
        .find(|window| window.xid == window_id)
        .and_then(|window| window.pid);
    if let Some(pid) =
        direct_pid.or_else(|| unique_atspi_pid_for_identity(&identity_for(window_id)?, atspi))
    {
        return Ok(format!("pid:{pid}"));
    }
    app_id_for_window(window_id).ok_or_else(|| no_app_id(window_id))
}

/// Correlate a connection-local native toplevel with its AT-SPI process. Exact
/// titles are the same bridge used by window enumeration; requiring one unique
/// PID prevents a shared toolkit app_id from silently selecting another app.
fn unique_atspi_pid_for_identity(
    identity: &ToplevelIdentity,
    windows: &[WindowInfo],
) -> Option<u32> {
    if identity.title.is_empty() {
        return None;
    }
    let mut pids = windows
        .iter()
        .filter(|window| window.title == identity.title)
        .filter_map(|window| window.pid)
        .collect::<Vec<_>>();
    pids.sort_unstable();
    pids.dedup();
    (pids.len() == 1).then(|| pids[0])
}

/// Focus-free type into the window's surface (no focus change). Rejects any
/// character the compositor cannot emit before touching the socket.
pub fn inject_type_text(req: Request<'_>, target_pid: u32, text: &str) -> anyhow::Result<()> {
    validate_injectable_text(text)?;
    let app = inject_app(target_pid)?;
    inject_send(req, &[format!("t {app} {}", to_hex(text))])
}

/// Focus-free named-key press into the window's surface. Rejects any key
/// outside the compositor's whitelist before touching the socket.
pub fn inject_press_key(req: Request<'_>, target_pid: u32, key: &str) -> anyhow::Result<()> {
    validate_injectable_key(key)?;
    let app = inject_app(target_pid)?;
    inject_send(req, &[format!("k {app} {}", key.trim())])
}

/// Focus-free modifier chord into the target surface.
pub fn inject_hotkey(req: Request<'_>, target_pid: u32, keys: &[String]) -> anyhow::Result<()> {
    let (modifiers, key) = validate_injectable_hotkey(keys)?;
    let app = inject_app(target_pid)?;
    inject_send(req, &[format!("h {app} {modifiers} {key}")])
}

/// Focus-free wheel/axis input at one target-local point.
pub fn inject_scroll(
    req: Request<'_>,
    target_pid: u32,
    x: f64,
    y: f64,
    direction: &str,
    amount: u32,
) -> anyhow::Result<()> {
    let app = inject_app(target_pid)?;
    let (axis, value) = inject_scroll_axis(direction)?;
    let mut lines = vec![format!("m {app} 0 {x:.1} {y:.1}")];
    lines.extend((0..amount.max(1)).map(|_| format!("a {app} 0 {axis} {value:.1}")));
    inject_send(req, &lines)
}

/// Focus-free click into the window's surface via the nested cua-compositor.
/// Coordinates are window-local, matching the rest of the inject protocol.
pub fn inject_click(
    req: Request<'_>,
    target_pid: u32,
    x: f64,
    y: f64,
    count: u32,
    button: u8,
) -> anyhow::Result<()> {
    let app = inject_app(target_pid)?;
    let btn = evdev_pointer_button(button);
    InjectSocket::open(req)?.gesture(|socket| {
        let point = format!("m {app} 0 {x:.1} {y:.1}");
        for i in 0..count.max(1) {
            // Give the compositor a frame boundary between clicks.
            if i > 0 {
                socket.send(&point)?;
            }
            socket.send(&point)?;
            socket.press(&format!("b {app} 0 {btn} 1"), format!("b {app} 0 {btn} 0"))?;
            socket.release()?;
        }
        Ok(())
    })
}

/// A single pointer drag for `inject_parallel_drags`: window-local waypoints,
/// driven by cursor `idx` so several run concurrently on one window.
pub struct InjectDrag {
    pub app_id: String,
    pub idx: usize,
    pub x_button: u8,
    pub path: Vec<(f64, f64)>,
    pub duration_ms: u64,
    pub steps: usize,
}

/// Every motion of `drags` as (when it is due after the press, step, index of
/// its drag), in sending order: each drag spreads its own steps over its own
/// duration, and motions due together alternate between the drags.
fn drag_schedule(drags: &[InjectDrag]) -> Vec<(Duration, usize, usize)> {
    let mut motions = Vec::new();
    for (i, d) in drags.iter().enumerate() {
        let steps = d.steps.max(d.path.len().saturating_sub(1)).max(1);
        let duration = Duration::from_millis(d.duration_ms);
        motions.extend((1..=steps).map(|s| (duration.mul_f64(s as f64 / steps as f64), s, i)));
    }
    motions.sort_unstable();
    motions
}

/// Run N pointer drags concurrently on their target windows: each cursor presses
/// at its start, glides through its (interleaved) waypoints over its duration,
/// and releases. This is true multi-cursor — each `idx` is an independent
/// cursor in the compositor.
pub fn inject_parallel_drags(req: Request<'_>, drags: &[InjectDrag]) -> anyhow::Result<()> {
    if drags.is_empty() {
        return Ok(());
    }
    run_drags(req, InjectSocket::open(req)?, drags)
}

fn run_drags(
    req: Request<'_>,
    socket: InjectSocket<'_>,
    drags: &[InjectDrag],
) -> anyhow::Result<()> {
    let samples: Vec<Vec<(f64, f64)>> = drags
        .iter()
        .map(|d| {
            // Validate non-empty finite coordinates before starting any press.
            crate::input::Polyline::new(&d.path)?;
            Ok(DragPath::through(d.path.clone(), d.steps)
                .points()
                .collect())
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let schedule = drag_schedule(drags);
    let longest = schedule.last().map(|&(due, ..)| due).unwrap_or_default();
    socket.gesture(|socket| {
        socket.end = req.deadline(longest + Duration::from_secs(5));
        for d in drags {
            let (x, y) = d.path[0];
            socket.send(&format!("m {} {} {x:.1} {y:.1}", d.app_id, d.idx))?;
            let button = format!(
                "b {} {} {}",
                d.app_id,
                d.idx,
                evdev_pointer_button(d.x_button)
            );
            socket.press(&format!("{button} 1"), format!("{button} 0"))?;
        }
        let pressed = std::time::Instant::now();
        for (due, step, i) in schedule {
            req.pause(due.saturating_sub(pressed.elapsed()));
            let d = &drags[i];
            let (x, y) = samples[i][step - 1];
            socket.send(&format!("m {} {} {x:.1} {y:.1}", d.app_id, d.idx))?;
        }
        Ok(())
    })
}

/// Focus-free single drag using the same per-surface path as parallel drags.
pub fn inject_drag(
    req: Request<'_>,
    target_pid: u32,
    path: Vec<(f64, f64)>,
    duration_ms: u64,
    steps: usize,
    x_button: u8,
) -> anyhow::Result<()> {
    let app_id = inject_app(target_pid)?;
    inject_parallel_drags(
        req,
        &[InjectDrag {
            app_id,
            idx: 0,
            x_button,
            path,
            duration_ms,
            steps,
        }],
    )
}

/// The nested cua-compositor as a [`WaylandCompositor`]: its control socket
/// focuses, types and captures by the process that owns a surface.
pub(super) struct Adapter;

impl WaylandCompositor for Adapter {
    fn detect(&self) -> bool {
        is_inject_mode()
    }

    fn activate(&self, req: Request<'_>, _id: u64, pid: Option<u32>) -> Outcome<()> {
        Outcome::when(is_inject_mode(), || {
            let pid = pid.context(
                "foreground_unavailable: cua-compositor activation requires a verified target pid",
            )?;
            inject_send(req, &[format!("f {pid}")])?;
            req.pause(Duration::from_millis(60));
            Ok(())
        })
    }

    fn capture_window(&self, id: u64, pid: Option<u32>) -> Outcome<CapturedImage> {
        super::cua_compositor_capture::capture(id, pid)
            .map(CapturedImage::Rgba)
            .map_err(|error| surface_identity_unproven(id, format!("cua-compositor: {error:#}")))
            .into()
    }

    /// Keys and chords for the verified foreground target, so only without a
    /// window to focus first.
    fn send_keys(
        &self,
        req: Request<'_>,
        window: Option<u64>,
        keys: Keyboard<'_>,
    ) -> Outcome<KeyboardVia> {
        Outcome::when(window.is_none() && is_inject_mode(), || {
            let pid = inject_focused_pid(req)?;
            match keys {
                Keyboard::Text(text) => inject_type_text(req, pid, text),
                Keyboard::Key(key) => inject_press_key(req, pid, key),
                Keyboard::Chord(keys) => inject_hotkey(req, pid, keys),
            }?;
            Ok(KeyboardVia::Compositor)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::windows::tests::window;
    use super::*;

    #[test]
    fn a_nested_keyboard_send_borrows_only_its_own_requests_target() {
        let req = crate::input::Request {
            target: Some(cua_driver_core::desktop_state::Window { pid: 7, id: 42 }),
            ..Default::default()
        };
        assert_eq!(super::inject_focused_pid(req).unwrap(), 7);
        assert!(crate::input::Request::default().target.is_none());
    }

    #[test]
    fn inject_target_correlates_native_identity_to_unique_atspi_pid() {
        let identity = ToplevelIdentity {
            title: "Unique sentinel".into(),
            app_id: "electron".into(),
        };
        let windows = vec![
            window(10, Some(100), "Background fixture"),
            window(20, Some(200), "Unique sentinel"),
        ];
        assert_eq!(
            unique_atspi_pid_for_identity(&identity, &windows),
            Some(200)
        );
    }

    #[test]
    fn inject_target_prefers_explicit_positive_pid() {
        assert_eq!(inject_app(123).unwrap(), "root:123");
        assert!(inject_app(0).is_err());
    }

    #[test]
    fn inject_target_refuses_ambiguous_title_pid_correlation() {
        let identity = ToplevelIdentity {
            title: "Shared title".into(),
            app_id: "electron".into(),
        };
        let windows = vec![
            window(10, Some(100), "Shared title"),
            window(20, Some(200), "Shared title"),
        ];
        assert_eq!(unique_atspi_pid_for_identity(&identity, &windows), None);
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
        apply_inject_geometry(&mut window, reply);
        assert_eq!(
            (window.x, window.y, window.width, window.height),
            (0, 0, 560, 757)
        );

        let older = parse_inject_geometry("geometry -26 -23 40 50").unwrap();
        apply_inject_geometry(&mut window, older);
        assert_eq!(
            (window.x, window.y, window.width, window.height),
            (40, 50, 560, 757)
        );
    }

    #[test]
    fn desktop_drag_sends_press_motions_and_release_at_the_endpoints() {
        assert_eq!(
            inject_drag_desktop_lines(&[(10, 20), (50, -20)], 4, 272),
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
            inject_drag_desktop_lines(&[(1, 2), (3, 4)], 0, 273),
            vec!["n 1 2", "p 1 2 273 1", "n 3 4", "p 3 4 273 0"]
        );
        // Multi-point drags press once, visit every interior waypoint, and release once.
        assert_eq!(
            inject_drag_desktop_lines(&[(0, 0), (10, 0), (10, 10)], 2, 272),
            vec!["n 0 0", "p 0 0 272 1", "n 10 0", "n 10 10", "p 10 10 272 0",]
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

    /// A control socket that takes `connections` clients one after another,
    /// answers every line `ok`, and returns when each line arrived.
    fn fake_compositor(
        path: &std::path::Path,
        connections: usize,
    ) -> std::thread::JoinHandle<Vec<(std::time::Instant, String)>> {
        use std::io::Write;
        let listener = std::os::unix::net::UnixListener::bind(path).unwrap();
        std::thread::spawn(move || {
            let mut lines = Vec::new();
            for _ in 0..connections {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                parse_inject_hello(&read_inject_line(&mut reader).unwrap()).unwrap();
                writeln!(stream, "{INJECT_PROTO_HELLO}").unwrap();
                while let Ok(line) = read_inject_line(&mut reader) {
                    lines.push((std::time::Instant::now(), line.trim().to_owned()));
                    writeln!(stream, "ok").unwrap();
                }
            }
            lines
        })
    }

    fn straight_drag(idx: usize, to: f64, duration_ms: u64, steps: usize) -> InjectDrag {
        InjectDrag {
            app_id: "root:7".into(),
            idx,
            x_button: 1,
            path: vec![(0.0, 0.0), (to, 0.0)],
            duration_ms,
            steps,
        }
    }

    #[test]
    fn a_window_drag_holds_the_button_for_its_duration() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input");
        let server = fake_compositor(&path, 1);
        let req = Request::default();
        let socket = InjectSocket::connect(req, path.to_string_lossy().into_owned()).unwrap();
        run_drags(req, socket, &[straight_drag(0, 40.0, 200, 4)]).unwrap();
        let (at, lines): (Vec<_>, Vec<_>) = server.join().unwrap().into_iter().unzip();
        assert_eq!(
            lines,
            [
                "m root:7 0 0.0 0.0",
                "b root:7 0 272 1",
                "m root:7 0 10.0 0.0",
                "m root:7 0 20.0 0.0",
                "m root:7 0 30.0 0.0",
                "m root:7 0 40.0 0.0",
                "b root:7 0 272 0",
            ]
        );
        // The press is timed when it arrives and the pacing starts once it is
        // acknowledged, so the hold is never shorter than the duration.
        assert!(at[6] - at[1] >= Duration::from_millis(200), "{at:?}");
        assert!(at[3] - at[1] >= Duration::from_millis(100), "{at:?}");
    }

    #[test]
    fn parallel_drags_keep_their_own_pace_and_alternate_when_due_together() {
        let order = |drags: &[InjectDrag]| {
            drag_schedule(drags)
                .into_iter()
                .map(|(due, step, drag)| (due.as_millis(), step, drag))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            order(&[straight_drag(0, 1.0, 100, 2), straight_drag(1, 1.0, 200, 2)]),
            [(50, 1, 0), (100, 1, 1), (100, 2, 0), (200, 2, 1)]
        );
        // Without a duration the cursors still move in turn.
        assert_eq!(
            order(&[straight_drag(0, 1.0, 0, 2), straight_drag(1, 1.0, 0, 0)]),
            [(0, 1, 0), (0, 1, 1), (0, 2, 0)]
        );
    }

    #[test]
    fn abandoned_drag_releases_only_the_pressed_buttons_on_a_clean_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input");
        let server = fake_compositor(&path, 2);
        let action = crate::input::action::Action::new(Duration::from_secs(5));
        let socket =
            InjectSocket::connect(Request::new(&action), path.to_string_lossy().into_owned())
                .unwrap();
        let result = socket.gesture(|s| {
            s.press("b pid:3 0 272 1", "b pid:3 0 272 0".to_owned())?;
            action.abandon();
            s.press("b pid:7 1 272 1", "b pid:7 1 272 0".to_owned())
        });
        assert!(result.is_err());
        let lines = server.join().unwrap().into_iter().map(|(_, line)| line);
        assert_eq!(
            lines.collect::<Vec<_>>(),
            ["b pid:3 0 272 1", "b pid:3 0 272 0"]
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
}

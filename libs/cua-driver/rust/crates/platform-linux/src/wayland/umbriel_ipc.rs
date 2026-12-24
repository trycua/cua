// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Umbriel metadata and focus over the native `UMBRIEL_SOCKET` JSON-lines IPC.
//!
//! Like Sway, Umbriel is a wlroots compositor whose foreign-toplevel protocol
//! omits PIDs and exact desktop geometry. Its IPC socket supplies full window
//! metadata (`{"cmd":"windows"}`), output layout (`{"cmd":"outputs"}`), and
//! exact window focus (`{"cmd":"action","action":"window-focus","window":...}`).
//! Each request opens a connection to `UMBRIEL_SOCKET`, attests that its peer
//! PID matches `WAYLAND_DISPLAY`, and finishes by its deadline.

use std::collections::HashMap;
use std::io;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::Value;

use super::compositor_peer::{peer_pid, wayland_socket_with_timeout};

const QUERY_CAP: Duration = Duration::from_secs(1);
const FOCUS_CAP: Duration = Duration::from_secs(2);
const MAX_REPLY_BYTES: usize = 16 * 1024 * 1024;
/// Top 13 hex digits (52 bits) of Umbriel's 128-bit hex window id so the u64
/// stays safely below JS `Number.MAX_SAFE_INTEGER` (2^53 - 1).
const WINDOW_ID_HEX_DIGITS: usize = 13;

/// Compositor PID first attested for `UMBRIEL_SOCKET` in this process. Once
/// recognised, a changed peer or dropped socket refuses rather than falling
/// back to generic foreign-toplevel discovery.
static RECOGNIZED: OnceLock<libc::pid_t> = OnceLock::new();
/// Set when `UMBRIEL_SOCKET` is lastingly unrelated to this Wayland session so
/// non-Umbriel desktops do not re-probe on every call.
static UNRELATED: OnceLock<()> = OnceLock::new();

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Window {
    pub id: u64,
    pub raw_id: String,
    pub pid: u32,
    pub title: String,
    pub app_id: String,
    pub output: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub focused: bool,
    pub visible: bool,
    pub fullscreen: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
struct OutputPos {
    #[serde(default)]
    x: i32,
    #[serde(default)]
    y: i32,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
struct OutputSize {
    #[serde(default)]
    width: i32,
    #[serde(default)]
    height: i32,
}

fn default_true() -> bool {
    true
}

fn default_scale() -> f64 {
    1.0
}

#[derive(Debug, Deserialize)]
struct RawOutput {
    name: String,
    #[serde(default)]
    enabled: bool,
    #[serde(default = "default_true")]
    powered: bool,
    #[serde(default = "default_scale")]
    scale: f64,
    #[serde(default)]
    position: OutputPos,
    #[serde(default)]
    logical_size: OutputSize,
}

#[derive(Debug, Deserialize)]
struct RawWindow {
    id: String,
    /// `-1` when the client publishes no `_NET_WM_PID`.
    #[serde(default)]
    pid: Option<i64>,
    #[serde(default)]
    app_id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    output: String,
    #[serde(default)]
    x: i32,
    #[serde(default)]
    y: i32,
    #[serde(default)]
    w: i32,
    #[serde(default)]
    h: i32,
    #[serde(default)]
    active: bool,
    #[serde(default)]
    visible: bool,
    #[serde(default)]
    fullscreen: bool,
    #[serde(default)]
    minimized: bool,
    #[serde(default)]
    tab_hidden: bool,
    #[serde(default)]
    scratchpad: String,
}

fn remaining(deadline: Instant) -> Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        bail!("Umbriel IPC timed out");
    }
    Ok(left)
}

fn socket_path() -> Result<PathBuf> {
    let path = PathBuf::from(std::env::var_os("UMBRIEL_SOCKET").context("missing UMBRIEL_SOCKET")?);
    if !path.is_absolute() {
        bail!("UMBRIEL_SOCKET must be an absolute path");
    }
    Ok(path)
}

pub(crate) fn parse_window_id(raw_id: &str) -> Option<u64> {
    let prefix = raw_id.get(..WINDOW_ID_HEX_DIGITS)?;
    let parsed = u64::from_str_radix(prefix, 16).ok()?;
    (parsed != 0).then_some(parsed)
}

fn read_line_capped(stream: &mut impl Read) -> Result<Vec<u8>> {
    let mut reader = BufReader::new(stream.take((MAX_REPLY_BYTES + 1) as u64));
    let mut buf = Vec::new();
    let n = reader
        .read_until(b'\n', &mut buf)
        .context("Umbriel IPC reply unavailable")?;
    if n == 0 {
        bail!("Umbriel IPC closed without a reply");
    }
    if buf.len() > MAX_REPLY_BYTES {
        bail!("Umbriel IPC reply exceeds size limit");
    }
    Ok(buf)
}

fn unwrap_envelope(bytes: &[u8]) -> Result<Value> {
    let mut obj: serde_json::Map<String, Value> =
        serde_json::from_slice(bytes).context("invalid Umbriel IPC JSON reply")?;
    if let Some(err) = obj.remove("err") {
        let msg = err
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| err.to_string());
        bail!("Umbriel IPC error: {msg}");
    }
    // Action replies such as `window-focus` return `{"ok": null}`; checking key
    // presence avoids misreading JSON `null` as a missing `ok` field.
    obj.remove("ok")
        .context("Umbriel IPC reply missing `ok` field")
}

/// Send one JSON-line request over a newly attested `UMBRIEL_SOCKET` connection
/// and return the unwrapped `ok` JSON value by `deadline`.
fn request_on_stream(stream: &mut UnixStream, payload: &[u8], deadline: Instant) -> Result<Value> {
    stream.set_write_timeout(Some(remaining(deadline)?))?;
    stream.write_all(payload)?;
    if !payload.ends_with(b"\n") {
        stream.write_all(b"\n")?;
    }
    stream.set_read_timeout(Some(remaining(deadline)?))?;
    let reply = read_line_capped(stream)?;
    unwrap_envelope(&reply)
}

fn attest_peer(
    pinned: Option<libc::pid_t>,
    ipc_pid: libc::pid_t,
    wayland_pid: libc::pid_t,
) -> Result<libc::pid_t> {
    if ipc_pid != wayland_pid {
        bail!("UMBRIEL_SOCKET is served by pid {ipc_pid} but WAYLAND_DISPLAY by pid {wayland_pid}");
    }
    if let Some(expected) = pinned {
        if expected != ipc_pid {
            bail!(
                "Umbriel was recognised as pid {expected}, but the compositor is now pid {ipc_pid}"
            );
        }
    }
    Ok(ipc_pid)
}

fn connect_attested(deadline: Instant) -> Result<(UnixStream, libc::pid_t)> {
    let path = socket_path()?;
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    socket.connect_timeout(&socket2::SockAddr::unix(&path)?, remaining(deadline)?)?;
    let stream: UnixStream = socket.into();
    let wayland = wayland_socket_with_timeout(remaining(deadline)?)?;
    let ipc_pid = peer_pid(stream.as_raw_fd())?;
    let wl_pid = peer_pid(wayland.as_raw_fd())?;
    let pid = attest_peer(RECOGNIZED.get().copied(), ipc_pid, wl_pid)?;
    let _ = RECOGNIZED.set(pid);
    Ok((stream, pid))
}

fn request(payload: &[u8], deadline: Instant) -> Result<Value> {
    let (mut stream, _) = connect_attested(deadline)?;
    request_on_stream(&mut stream, payload, deadline)
}

fn rects_intersect(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> bool {
    let (ax, ay, aw, ah) = a;
    let (bx, by, bw, bh) = b;
    if aw <= 0 || ah <= 0 || bw <= 0 || bh <= 0 {
        return false;
    }
    let ax2 = i64::from(ax) + i64::from(aw);
    let ay2 = i64::from(ay) + i64::from(ah);
    let bx2 = i64::from(bx) + i64::from(bw);
    let by2 = i64::from(by) + i64::from(bh);
    i64::from(ax) < bx2 && ax2 > i64::from(bx) && i64::from(ay) < by2 && ay2 > i64::from(by)
}

fn parse_windows_with_outputs(
    windows_val: Value,
    outputs_val: Option<Value>,
) -> Result<Vec<Window>> {
    let raw_windows: Vec<RawWindow> =
        serde_json::from_value(windows_val).context("invalid Umbriel windows payload")?;
    let output_rects: HashMap<String, (i32, i32, i32, i32)> = outputs_val
        .and_then(|v| serde_json::from_value::<Vec<RawOutput>>(v).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|o| o.enabled && o.logical_size.width > 0 && o.logical_size.height > 0)
        .map(|o| {
            (
                o.name,
                (
                    o.position.x,
                    o.position.y,
                    o.logical_size.width,
                    o.logical_size.height,
                ),
            )
        })
        .collect();

    let mut out = Vec::with_capacity(raw_windows.len());
    for raw in raw_windows {
        let Some(pid) = raw
            .pid
            .and_then(|p| u32::try_from(p).ok())
            .filter(|p| *p != 0)
        else {
            continue;
        };
        let Some(id) = parse_window_id(&raw.id) else {
            continue;
        };
        let in_output = output_rects
            .get(&raw.output)
            .is_none_or(|&(ox, oy, ow, oh)| {
                rects_intersect((raw.x, raw.y, raw.w, raw.h), (ox, oy, ow, oh))
            });
        let visible = raw.visible
            && !raw.minimized
            && !raw.tab_hidden
            && raw.scratchpad.is_empty()
            && raw.w > 0
            && raw.h > 0
            && in_output;
        out.push(Window {
            id,
            raw_id: raw.id,
            pid,
            title: raw.title,
            app_id: raw.app_id,
            output: raw.output,
            x: raw.x,
            y: raw.y,
            width: raw.w.max(0) as u32,
            height: raw.h.max(0) as u32,
            focused: raw.active,
            visible,
            fullscreen: raw.fullscreen,
        });
    }
    Ok(out)
}

fn query_outputs(deadline: Instant) -> Result<Vec<RawOutput>> {
    let outputs_val = request(br#"{"cmd":"outputs"}"#, deadline)?;
    serde_json::from_value(outputs_val).context("invalid Umbriel outputs payload")
}

fn desktop_frame_from_outputs(raw_outputs: &[RawOutput]) -> Result<super::hyprland::DesktopFrame> {
    let mut outputs = Vec::new();
    let mut scale: f64 = 0.0;
    let mut min_x = i64::MAX;
    let mut min_y = i64::MAX;
    let mut max_x = i64::MIN;
    let mut max_y = i64::MIN;

    for raw in raw_outputs {
        if !raw.enabled || !raw.powered {
            continue;
        }
        let Ok(width) = u32::try_from(raw.logical_size.width) else {
            continue;
        };
        let Ok(height) = u32::try_from(raw.logical_size.height) else {
            continue;
        };
        if width == 0 || height == 0 {
            continue;
        }
        let out_scale = if raw.scale.is_finite() && raw.scale > 0.0 {
            raw.scale
        } else {
            1.0
        };
        scale = scale.max(out_scale);
        let x1 = i64::from(raw.position.x);
        let y1 = i64::from(raw.position.y);
        let x2 = x1 + i64::from(width);
        let y2 = y1 + i64::from(height);
        min_x = min_x.min(x1);
        min_y = min_y.min(y1);
        max_x = max_x.max(x2);
        max_y = max_y.max(y2);
        outputs.push(super::hyprland::FrameOutput {
            name: raw.name.clone(),
            x: raw.position.x,
            y: raw.position.y,
            width,
            height,
        });
    }

    if outputs.is_empty() {
        bail!("Umbriel has no enabled powered output");
    }
    let frame_x = i32::try_from(min_x).context("Umbriel output origin x out of range")?;
    let frame_y = i32::try_from(min_y).context("Umbriel output origin y out of range")?;
    let width = u32::try_from(max_x - min_x).context("Umbriel desktop width out of range")?;
    let height = u32::try_from(max_y - min_y).context("Umbriel desktop height out of range")?;
    if width == 0 || height == 0 || width > 32_768 || height > 32_768 {
        bail!(
            "Umbriel outputs span {width}x{height} logical pixels, too large for one desktop frame"
        );
    }

    Ok(super::hyprland::DesktopFrame {
        x: frame_x,
        y: frame_y,
        width,
        height,
        scale: if scale > 0.0 { scale } else { 1.0 },
        outputs,
    })
}

/// The desktop frame and virtual-pointer space from one Umbriel outputs query.
pub fn desktop_snapshot() -> Result<super::hyprland::DesktopSnapshot> {
    let deadline = crate::interaction::operation_deadline(QUERY_CAP);
    let raw_outputs = query_outputs(deadline)?;
    let frame = desktop_frame_from_outputs(&raw_outputs)?;
    let pointer = Some((frame.x, frame.y, frame.width, frame.height));
    Ok(super::hyprland::DesktopSnapshot { frame, pointer })
}

/// Pointer space for `zwlr_virtual_pointer_v1::motion_absolute`:
/// `(origin_x, origin_y, width, height)` spanning every enabled powered output.
pub fn pointer_space() -> Result<(i32, i32, u32, u32)> {
    let frame = desktop_snapshot()?.frame;
    Ok((frame.x, frame.y, frame.width, frame.height))
}

/// Compose every Umbriel output's screencopy into the logical bounding-box desktop frame.
pub fn compose_desktop_capture(frame: &super::hyprland::DesktopFrame) -> Result<Vec<u8>> {
    let canvas = super::hyprland::compose_frame(frame, |output| {
        let png = super::umbriel_capture_output_png(&output.name)?;
        Ok(image::load_from_memory_with_format(&png, image::ImageFormat::Png)?.to_rgba8())
    })?;
    let mut encoded = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(canvas).write_to(&mut encoded, image::ImageFormat::Png)?;
    Ok(encoded.into_inner())
}

/// The desktop frame plus the monitor list `get_desktop_state` reports.
pub fn screen_report() -> Result<(super::hyprland::DesktopFrame, Value)> {
    let deadline = crate::interaction::operation_deadline(QUERY_CAP);
    let raw_outputs = query_outputs(deadline)?;
    let frame = desktop_frame_from_outputs(&raw_outputs)?;
    let monitors: Vec<Value> = raw_outputs
        .iter()
        .filter(|o| o.enabled && o.logical_size.width > 0 && o.logical_size.height > 0)
        .map(|o| {
            let scale = if o.scale.is_finite() && o.scale > 0.0 {
                o.scale
            } else {
                frame.scale
            };
            if o.powered {
                serde_json::json!({
                    "name": o.name,
                    "width": o.logical_size.width,
                    "height": o.logical_size.height,
                    "scale": scale,
                    "powered": true,
                    "frame_x": o.position.x - frame.x,
                    "frame_y": o.position.y - frame.y,
                })
            } else {
                serde_json::json!({
                    "name": o.name,
                    "width": o.logical_size.width,
                    "height": o.logical_size.height,
                    "scale": scale,
                    "powered": false,
                })
            }
        })
        .collect();
    Ok((frame, Value::Array(monitors)))
}

fn query_windows(deadline: Instant) -> Result<Vec<Window>> {
    let windows_val = request(br#"{"cmd":"windows"}"#, deadline)?;
    let outputs_val = request(br#"{"cmd":"outputs"}"#, deadline).ok();
    parse_windows_with_outputs(windows_val, outputs_val)
}

/// Whether the current Wayland session is attested to an Umbriel compositor.
///
/// Once recognised, this remains `true` for the life of the process so a later
/// socket failure refuses instead of silently falling back to a different
/// window-id namespace.
pub fn is_session() -> bool {
    if RECOGNIZED.get().is_some() {
        return true;
    }
    if UNRELATED.get().is_some() {
        return false;
    }
    if std::env::var_os("UMBRIEL_SOCKET").is_none_or(|s| s.is_empty()) {
        return false;
    }
    let deadline = crate::interaction::operation_deadline(QUERY_CAP);
    match connect_attested(deadline) {
        Ok((_, pid)) => {
            tracing::info!(pid, "Umbriel session recognised");
            true
        }
        Err(err) => {
            let lasting = err.downcast_ref::<io::Error>().is_some_and(|e| {
                matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                )
            }) || err.to_string().contains("different compositor")
                || err.to_string().contains("served by pid");
            if lasting {
                let _ = UNRELATED.set(());
                false
            } else {
                true
            }
        }
    }
}

/// Query attested Umbriel windows using the default query deadline.
pub fn list_windows_result() -> Result<Vec<Window>> {
    query_windows(crate::interaction::operation_deadline(QUERY_CAP))
}

pub fn list_windows() -> Option<Vec<Window>> {
    if !is_session() {
        return None;
    }
    list_windows_result().ok()
}

pub fn window_for_id(id: u64) -> Option<Window> {
    list_windows()?.into_iter().find(|window| window.id == id)
}

pub fn raw_id_for(id: u64) -> Option<String> {
    window_for_id(id).map(|window| window.raw_id)
}

pub fn window_for_pid(pid: u32) -> Option<Window> {
    list_windows()?
        .into_iter()
        .filter(|window| window.pid == pid && window.width > 0 && window.height > 0)
        .max_by_key(|window| {
            (
                window.focused,
                window.visible,
                u64::from(window.width) * u64::from(window.height),
            )
        })
}

pub fn window_for_title(title: &str) -> Option<Window> {
    list_windows()?
        .into_iter()
        .filter(|window| {
            window.width > 0
                && window.height > 0
                && (window.title == title
                    || (!window.title.is_empty() && title.starts_with(&window.title))
                    || (!title.is_empty() && window.title.starts_with(title)))
        })
        .max_by_key(|window| (window.focused, window.visible))
}

pub fn window_for_app_id(app_id: &str) -> Option<Window> {
    if app_id.is_empty() {
        return None;
    }
    list_windows()?
        .into_iter()
        .filter(|window| window.width > 0 && window.height > 0 && window.app_id == app_id)
        .max_by_key(|window| (window.focused, window.visible))
}

/// The globally active Umbriel window's `(pid, id)` by `deadline`.
pub fn focused(deadline: Instant) -> Result<Option<(u32, u64)>> {
    Ok(query_windows(deadline)?
        .into_iter()
        .find(|window| window.focused)
        .map(|window| (window.pid, window.id)))
}

/// Focus exact Umbriel window `id` of `pid` and read the focus back by `deadline`.
pub fn focus(pid: u32, id: u64, deadline: Instant) -> Result<()> {
    let window = query_windows(deadline)?
        .into_iter()
        .find(|w| w.id == id)
        .with_context(|| format!("Umbriel window {id} not found"))?;
    if window.pid != pid {
        bail!(
            "Umbriel window {id} is owned by pid {}, not pid {pid}",
            window.pid
        );
    }
    let payload = serde_json::json!({
        "cmd": "action",
        "action": "window-focus",
        "window": window.raw_id,
    })
    .to_string();
    request(payload.as_bytes(), deadline)
        .with_context(|| format!("Umbriel refused to focus exact window {id}"))?;
    let confirmed = crate::interaction::confirm(deadline, |deadline| {
        let observed = match focused(deadline) {
            Ok(focused) => crate::interaction::facts::Fact::Known(focused),
            Err(error) => crate::interaction::facts::Fact::Unknown(error.to_string()),
        };
        Ok::<_, ()>(crate::interaction::policy::focused(&(pid, id), &observed))
    })
    .unwrap_or(false);
    if !confirmed {
        bail!("Umbriel did not confirm focus on exact window {id}");
    }
    Ok(())
}

/// Activate an Umbriel window by exact `window_id` (optionally verifying `target_pid`).
pub fn activate(window_id: u64, target_pid: Option<u32>) -> Result<()> {
    let deadline = crate::interaction::operation_deadline(FOCUS_CAP);
    let window = query_windows(deadline)?
        .into_iter()
        .find(|w| w.id == window_id)
        .with_context(|| format!("Umbriel window {window_id} not found"))?;
    if let Some(pid) = target_pid {
        if window.pid != pid {
            bail!(
                "Umbriel window {window_id} is owned by pid {}, not pid {pid}",
                window.pid
            );
        }
    }
    focus(window.pid, window_id, deadline)
}

pub fn window_origin_for_pid(pid: u32) -> Option<(i32, i32)> {
    window_for_pid(pid).map(|window| (window.x, window.y))
}

pub fn window_origin_for_title(title: &str) -> Option<(i32, i32)> {
    window_for_title(title).map(|window| (window.x, window.y))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_window_id_keeps_52_bit_prefix_and_rejects_bad_inputs() {
        let id = parse_window_id("df194953e4aec9a9b0418a8b2a5f9992").expect("valid hex");
        assert_eq!(id, 0xdf194953e4aec);
        assert!(id < (1u64 << 53));
        assert!(parse_window_id("00000000000000000000000000000000").is_none());
        assert!(parse_window_id("short").is_none());
        assert!(parse_window_id("zzzzzzzzzzzzz").is_none());
    }

    #[test]
    fn envelope_unwraps_ok_and_reports_errors() {
        let ok = unwrap_envelope(br#"{"ok":[1,2]}"#).expect("ok envelope");
        assert_eq!(ok, json!([1, 2]));
        let err = unwrap_envelope(br#"{"err":"unknown window"}"#).unwrap_err();
        assert!(err.to_string().contains("unknown window"));
        assert!(unwrap_envelope(b"{}").is_err());
        assert!(unwrap_envelope(b"not json").is_err());
    }

    #[test]
    fn parses_scrolling_strip_and_multi_output_visibility_and_focus() {
        let outputs = json!([
            {
                "name": "HDMI-A-1",
                "enabled": true,
                "position": {"x": 0, "y": 0},
                "logical_size": {"width": 2560, "height": 1440}
            },
            {
                "name": "DP-4",
                "enabled": true,
                "position": {"x": 2560, "y": 0},
                "logical_size": {"width": 2560, "height": 1440}
            }
        ]);
        let windows = json!([
            {
                "id": "df194953e4aec9a9b0418a8b2a5f9992",
                "pid": 100,
                "app_id": "kitty",
                "title": "active terminal",
                "output": "HDMI-A-1",
                "x": 8, "y": 56, "w": 2544, "h": 1376,
                "active": true, "visible": true, "fullscreen": false
            },
            {
                "id": "c40ed41387f0e7ced340116ce3340689",
                "pid": 101,
                "app_id": "kitty",
                "title": "offscreen scrolled right on HDMI-A-1",
                "output": "HDMI-A-1",
                "x": 2563, "y": 56, "w": 2544, "h": 1376,
                "active": false, "visible": true, "fullscreen": false
            },
            {
                "id": "b5750445fa328aaf3b805138f8388feb",
                "pid": 102,
                "app_id": "brave-origin",
                "title": "other workspace",
                "output": "HDMI-A-1",
                "x": 8, "y": 56, "w": 2544, "h": 1376,
                "active": false, "visible": false, "fullscreen": false
            },
            {
                "id": "5806424b491c9ff77678c966354b1a00",
                "pid": 103,
                "app_id": "org.keepassxc.KeePassXC",
                "title": "KeePassXC on DP-4",
                "output": "DP-4",
                "x": 2568, "y": 56, "w": 2544, "h": 1376,
                "active": false, "visible": true, "fullscreen": false
            }
        ]);

        let parsed = parse_windows_with_outputs(windows, Some(outputs)).expect("parse");
        assert_eq!(parsed.len(), 4);
        assert!(parsed[0].focused && parsed[0].visible);
        // Scrolled past HDMI-A-1 right edge (2563 >= 2560): NOT visible even though raw visible=true
        assert!(!parsed[1].visible);
        assert!(!parsed[1].focused);
        // Other workspace: NOT visible, NOT focused
        assert!(!parsed[2].visible && !parsed[2].focused);
        // On DP-4 [2560..5120]: visible, NOT globally focused
        assert!(parsed[3].visible && !parsed[3].focused);
        assert_eq!((parsed[3].x, parsed[3].y), (2568, 56));
    }

    #[test]
    fn unwrap_envelope_accepts_null_ok_and_rejects_errors() {
        assert_eq!(
            unwrap_envelope(
                br#"{"ok":null}
"#
            )
            .unwrap(),
            Value::Null
        );
        assert_eq!(
            unwrap_envelope(
                br#"{"ok":[1,2]}
"#
            )
            .unwrap(),
            serde_json::json!([1, 2])
        );
        assert!(unwrap_envelope(
            br#"{"err":"no such window"}
"#
        )
        .is_err());
        assert!(unwrap_envelope(
            br#"{}
"#
        )
        .is_err());
    }

    #[test]
    fn skips_windows_without_a_published_pid() {
        // Umbriel reports `pid: -1` for an X11 client that publishes no
        // `_NET_WM_PID`; that window alone is skipped.
        let windows = json!([
            {
                "id": "df194953e4aec9a9b0418a8b2a5f9992",
                "pid": -1,
                "app_id": "xclock",
                "x": 0, "y": 0, "w": 200, "h": 200,
                "visible": true
            },
            {
                "id": "c40ed41387f0e7ced340116ce3340689",
                "pid": 101,
                "app_id": "kitty",
                "x": 0, "y": 0, "w": 800, "h": 600,
                "visible": true
            }
        ]);
        let parsed = parse_windows_with_outputs(windows, None).expect("parse");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].pid, 101);
    }

    #[test]
    fn desktop_frame_spans_powered_outputs_and_skips_standby() {
        let raw: Vec<RawOutput> = serde_json::from_value(serde_json::json!([
            {
                "name": "HDMI-A-1",
                "enabled": true,
                "powered": true,
                "scale": 1.0,
                "position": {"x": 0, "y": 0},
                "logical_size": {"width": 2560, "height": 1440}
            },
            {
                "name": "DP-4",
                "enabled": true,
                "powered": true,
                "scale": 1.5,
                "position": {"x": 2560, "y": 0},
                "logical_size": {"width": 2560, "height": 1440}
            },
            {
                "name": "DP-5",
                "enabled": true,
                "powered": false,
                "scale": 1.0,
                "position": {"x": 5120, "y": 0},
                "logical_size": {"width": 1920, "height": 1080}
            }
        ]))
        .unwrap();
        let frame = desktop_frame_from_outputs(&raw).unwrap();
        assert_eq!(
            (frame.x, frame.y, frame.width, frame.height),
            (0, 0, 5120, 1440)
        );
        assert_eq!(frame.scale, 1.5);
        assert_eq!(frame.outputs.len(), 2);
        assert!(desktop_frame_from_outputs(&[]).is_err());
    }

    #[test]
    fn attest_peer_pins_recognised_pid_and_rejects_mismatch() {
        assert_eq!(attest_peer(None, 42, 42).unwrap(), 42);
        assert_eq!(attest_peer(Some(42), 42, 42).unwrap(), 42);
        assert!(attest_peer(None, 42, 99).is_err());
        assert!(attest_peer(Some(42), 99, 99).is_err());
    }

    #[test]
    fn json_line_round_trip_over_unix_stream() {
        let (mut client, mut server) = UnixStream::pair().expect("pair");
        let handle = std::thread::spawn(move || {
            let mut line = String::new();
            let mut reader = BufReader::new(&server);
            reader.read_line(&mut line).expect("read req");
            assert_eq!(line, "{\"cmd\":\"windows\"}\n");
            server.write_all(b"{\"ok\":[]}\n").expect("write reply");
        });
        let val = request_on_stream(
            &mut client,
            br#"{"cmd":"windows"}"#,
            Instant::now() + Duration::from_secs(2),
        )
        .expect("round trip");
        assert_eq!(val, json!([]));
        handle.join().expect("server thread");
    }
}

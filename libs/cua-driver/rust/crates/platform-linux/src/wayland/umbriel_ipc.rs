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

#[derive(Debug, Deserialize)]
struct RawOutput {
    name: String,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    position: OutputPos,
    #[serde(default)]
    logical_size: OutputSize,
}

#[derive(Debug, Deserialize)]
struct RawWindow {
    id: String,
    #[serde(default)]
    pid: Option<u32>,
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

#[derive(Debug, Deserialize)]
struct Envelope {
    #[serde(default)]
    ok: Option<Value>,
    #[serde(default)]
    err: Option<String>,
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
    let env: Envelope = serde_json::from_slice(bytes).context("invalid Umbriel IPC JSON reply")?;
    if let Some(err) = env.err {
        bail!("Umbriel IPC error: {err}");
    }
    env.ok.context("Umbriel IPC reply missing `ok` field")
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
        let Some(pid) = raw.pid.filter(|p| *p != 0) else {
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

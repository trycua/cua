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

use super::capture::{exact_toplevel, screencopy_output};
use super::compositor::{focus_in_tree, focused_pid, Focused, Listing, WaylandCompositor};
use super::frame::{DesktopFrame, DesktopSnapshot, FrameOutput};
use super::geometry::Rect;
use super::identity::windows as ids;
use super::windows::{apply_pid_filter, window_info};
use crate::input::Request;
use crate::routes::{Backend, Outcome};
use cua_driver_core::desktop_state::foreground::operation_deadline;
use cua_driver_core::os::{Monitor, RawCapture};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::Value;

use crate::wayland_display::IpcCompositor::Umbriel;

const QUERY_CAP: Duration = Duration::from_secs(1);
const FOCUS_CAP: Duration = Duration::from_secs(2);
const MAX_REPLY_BYTES: usize = 16 * 1024 * 1024;
/// Top 13 hex digits (52 bits) of Umbriel's 128-bit hex window id so the u64
/// stays safely below JS `Number.MAX_SAFE_INTEGER` (2^53 - 1).
const WINDOW_ID_HEX_DIGITS: usize = 13;

use super::window_tree::{self, Surface, Window};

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

impl RawOutput {
    fn scale(&self) -> f64 {
        if self.scale.is_finite() && self.scale > 0.0 {
            self.scale
        } else {
            1.0
        }
    }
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
    stream.set_write_timeout(Some(Umbriel.remaining(deadline)?))?;
    stream.write_all(payload)?;
    if !payload.ends_with(b"\n") {
        stream.write_all(b"\n")?;
    }
    stream.set_read_timeout(Some(Umbriel.remaining(deadline)?))?;
    let reply = read_line_capped(stream)?;
    unwrap_envelope(&reply)
}

fn connect(deadline: Instant) -> Result<UnixStream> {
    let path = PathBuf::from(std::env::var_os("UMBRIEL_SOCKET").context("missing UMBRIEL_SOCKET")?);
    Umbriel.connect(&path, deadline)
}

fn request(payload: &[u8], deadline: Instant) -> Result<Value> {
    let mut stream = Umbriel.checked(connect(deadline), false, deadline)?;
    request_on_stream(&mut stream, payload, deadline)
}

/// A reported rectangle, whose size is negative when the server has none.
fn layout_rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
    Rect {
        x,
        y,
        width: width.max(0) as u32,
        height: height.max(0) as u32,
    }
}

fn parse_windows_with_outputs(
    windows_val: Value,
    outputs_val: Option<&Value>,
) -> Result<Vec<Window>> {
    let raw_windows: Vec<RawWindow> =
        serde_json::from_value(windows_val).context("invalid Umbriel windows payload")?;
    let outputs: HashMap<String, (Rect, f64)> = outputs_val
        .and_then(|v| Vec::<RawOutput>::deserialize(v).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|o| o.enabled && o.logical_size.width > 0 && o.logical_size.height > 0)
        .map(|o| {
            let (at, size, scale) = (o.position, o.logical_size, o.scale());
            let rect = layout_rect(at.x, at.y, size.width, size.height);
            (o.name, (rect, scale))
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
        let rect = layout_rect(raw.x, raw.y, raw.w, raw.h);
        let output = outputs.get(&raw.output);
        let in_output = output.is_none_or(|(output, _)| rect.intersects(output));
        let visible = raw.visible
            && !raw.minimized
            && !raw.tab_hidden
            && raw.scratchpad.is_empty()
            && raw.w > 0
            && raw.h > 0
            && in_output;
        out.push(Window {
            id,
            surface: Surface::Umbriel {
                identifier: raw.id,
                scale: output.map_or(1.0, |&(_, scale)| scale),
            },
            pid,
            title: raw.title,
            app_id: raw.app_id,
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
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

fn desktop_frame_from_outputs(raw_outputs: &[RawOutput]) -> Result<DesktopFrame> {
    let mut outputs = Vec::new();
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
        outputs.push(FrameOutput {
            scale: raw.scale(),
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
    Backend::Umbriel.desktop_frame(outputs)
}

pub fn desktop_snapshot() -> Result<DesktopSnapshot> {
    let deadline = operation_deadline(QUERY_CAP);
    let raw_outputs = query_outputs(deadline)?;
    let frame = desktop_frame_from_outputs(&raw_outputs)?;
    let pointer = Some(frame.bounds());
    Ok(DesktopSnapshot { frame, pointer })
}

/// The desktop frame plus the monitor list `get_desktop_state` reports.
pub fn screen_report() -> Result<(DesktopFrame, Vec<Monitor>)> {
    let deadline = operation_deadline(QUERY_CAP);
    let raw_outputs = query_outputs(deadline)?;
    let frame = desktop_frame_from_outputs(&raw_outputs)?;
    let monitors = raw_outputs
        .iter()
        .filter(|o| o.enabled && o.logical_size.width > 0 && o.logical_size.height > 0)
        .map(|o| Monitor {
            name: o.name.clone(),
            primary: false,
            size: Some((o.logical_size.width as u32, o.logical_size.height as u32)),
            scale: if o.scale.is_finite() && o.scale > 0.0 {
                o.scale
            } else {
                frame.scale
            },
            powered: o.powered,
            frame_origin: o
                .powered
                .then(|| frame.from_layout(o.position.x, o.position.y)),
        })
        .collect();
    Ok((frame, monitors))
}

fn query_windows(deadline: Instant) -> Result<(Vec<Window>, Result<Value>)> {
    let windows_val = request(br#"{"cmd":"windows"}"#, deadline)?;
    let outputs = request(br#"{"cmd":"outputs"}"#, deadline);
    let windows = parse_windows_with_outputs(windows_val, outputs.as_ref().ok())?;
    Ok((windows, outputs))
}

/// Whether the current Wayland session is attested to an Umbriel compositor.
///
/// Once recognised, this remains `true` for the life of the process so a later
/// socket failure refuses instead of silently falling back to a different
/// window-id namespace.
pub fn is_session() -> bool {
    if let Some(known) = Umbriel.known() {
        return known;
    }
    if std::env::var_os("UMBRIEL_SOCKET").is_none_or(|s| s.is_empty()) {
        return false;
    }
    let deadline = operation_deadline(QUERY_CAP);
    Umbriel.detect(connect(deadline), false, deadline)
}

/// Query attested Umbriel windows using the default query deadline.
pub fn list_windows_result() -> Result<Vec<Window>> {
    query_windows(operation_deadline(QUERY_CAP)).map(|(windows, _)| windows)
}

pub fn list_windows() -> Option<Vec<Window>> {
    if !is_session() {
        return None;
    }
    list_windows_result().ok()
}

/// The globally active Umbriel window's `(pid, id)` by `deadline`.
pub fn focused(deadline: Instant) -> Result<Option<(u32, u64)>> {
    let (windows, _) = query_windows(deadline)?;
    Ok(window_tree::focused(&windows))
}

/// Focus exact Umbriel window `id` of `pid` and read the focus back by `deadline`.
pub fn focus(pid: u32, id: u64, deadline: Instant) -> Result<()> {
    activate_by(id, Some(pid), deadline)
}

/// Activate an Umbriel window by exact `window_id` (optionally verifying `target_pid`).
pub fn activate(window_id: u64, target_pid: Option<u32>) -> Result<()> {
    activate_by(window_id, target_pid, operation_deadline(FOCUS_CAP))
}

fn activate_by(id: u64, pid: Option<u32>, deadline: Instant) -> Result<()> {
    let (windows, _) = query_windows(deadline)?;
    let window = windows
        .into_iter()
        .find(|w| w.id == id)
        .with_context(|| format!("Umbriel window {id} not found"))?;
    let pid = pid.unwrap_or(window.pid);
    if window.pid != pid {
        bail!(
            "Umbriel window {id} is owned by pid {}, not pid {pid}",
            window.pid
        );
    }
    let Surface::Umbriel { identifier, .. } = window.surface else {
        bail!("not an Umbriel window");
    };
    let payload = serde_json::json!({
        "cmd": "action",
        "action": "window-focus",
        "window": identifier,
    })
    .to_string();
    request(payload.as_bytes(), deadline)
        .with_context(|| format!("Umbriel refused to focus exact window {id}"))?;
    if !cua_driver_core::desktop_state::foreground::confirm_focus(deadline, (pid, id), focused) {
        bail!("Umbriel did not confirm focus on exact window {id}");
    }
    Ok(())
}

/// The logical size of a copied toplevel. Umbriel copies the window together
/// with any popup that reaches past it, at the output scale rounded up, so this
/// can be larger than the window.
fn logical_size((width, height): (u32, u32), scale: f64) -> (u32, u32) {
    // The tolerance keeps an inexact quotient from losing a whole pixel.
    let logical = |pixels: u32| ((f64::from(pixels) / scale + 1e-3) as u32).max(1);
    (logical(width), logical(height))
}

/// Umbriel as a [`WaylandCompositor`]: exact ids, layout and focus over IPC,
/// with pixels and pointer events through the wlroots protocols.
pub(super) struct Adapter;

impl WaylandCompositor for Adapter {
    fn detect(&self) -> bool {
        is_session()
    }

    fn list_windows(&self, pid: Option<u32>) -> Outcome<Listing> {
        if !is_session() {
            return Outcome::NotApplicable;
        }
        query_windows(operation_deadline(QUERY_CAP))
            .context("Umbriel window enumeration unavailable")
            .map(|(windows, outputs)| {
                let windows = windows
                    .into_iter()
                    .map(|w| {
                        let bounds = (w.x, w.y, w.width, w.height);
                        window_info(w.id, Some(w.pid), w.app_id, w.title, w.visible, bounds)
                    })
                    .collect();
                let frame = outputs
                    .and_then(|value| {
                        serde_json::from_value::<Vec<RawOutput>>(value)
                            .context("invalid Umbriel outputs payload")
                    })
                    .and_then(|outputs| desktop_frame_from_outputs(&outputs));
                Listing::with_frame(apply_pid_filter(windows, pid), frame)
            })
            .into()
    }

    fn window_pid(&self, id: u64) -> Outcome<Option<u32>> {
        Outcome::when(is_session(), || {
            Ok(window_tree::by_id(id).map(|window| window.pid))
        })
    }

    fn focused_pid(&self) -> Outcome<Option<u32>> {
        Outcome::when(is_session(), || Ok(focused_pid(focused)))
    }

    fn window_in_use(&self, pid: u32) -> Outcome<Option<u64>> {
        let windows = list_windows().unwrap_or_default();
        Outcome::Done(window_tree::by_pid(&windows, pid).map(|window| window.id))
    }

    fn activate(&self, _req: Request<'_>, id: u64, pid: Option<u32>) -> Outcome<()> {
        Outcome::when(is_session(), || activate(id, pid))
    }

    fn focus(
        &self,
        req: Request<'_>,
        target: cua_driver_core::desktop_state::Window,
    ) -> Outcome<Focused> {
        if !is_session() {
            return Outcome::NotApplicable;
        }
        let windows = list_windows().unwrap_or_default();
        focus_in_tree(req, target, &windows, focused, focus)
    }

    /// Copy the toplevel through its ext-foreign-toplevel-list identifier,
    /// for the live, verified owner of the window only.
    fn capture_window_pixels(&self, id: u64, pid: Option<u32>) -> Outcome<RawCapture> {
        if !is_session() {
            return Outcome::NotApplicable;
        }
        let window = list_windows().and_then(|ws| ws.into_iter().find(|w| w.id == id));
        if let Some(pid) = pid {
            let recorded_instance = ids()
                .owner(id)
                .filter(|&(p, _)| p == pid)
                .map(|(_, start)| start);
            let ownership = crate::foreign_toplevel_pid::umbriel_window_pid_ownership(
                pid,
                window.as_ref().map(|w| w.pid),
                recorded_instance,
                crate::proc_fs::process_instance_id,
                crate::proc_fs::is_process_live,
            );
            if let Err(error) =
                crate::foreign_toplevel_pid::verify_capture_ownership(pid, id, ownership)
            {
                return exact_toplevel(id, Err(error)).and_then(RawCapture::whole);
            }
        }
        match window.map(|window| window.surface) {
            Some(Surface::Umbriel { identifier, scale }) => {
                let copy = super::ext_screencopy::screenshot_toplevel(&identifier);
                exact_toplevel(id, copy).and_then(|image| {
                    let native = logical_size(image.dimensions()?, scale);
                    Ok(RawCapture { image, native })
                })
            }
            _ => Outcome::NotApplicable,
        }
    }

    fn capture_output(&self, name: &str) -> Outcome<image::RgbaImage> {
        screencopy_output(Some(name))
            .and_then(|copy| crate::capture::pixels(copy.frame))
            .into()
    }

    fn desktop_snapshot(&self) -> Result<DesktopSnapshot> {
        desktop_snapshot()
    }

    /// Composed even for one output: the generic copy picks its own output.
    fn capture_layout(&self) -> Result<(DesktopFrame, bool)> {
        Ok((desktop_snapshot()?.frame, true))
    }

    fn screen_report(&self) -> Result<(DesktopFrame, Vec<Monitor>)> {
        screen_report()
    }

    fn raises_for_pointer(&self) -> bool {
        true
    }

    fn raise_for_pointer(&self, id: u64) -> Result<()> {
        activate(id, None)
    }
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

        let parsed = parse_windows_with_outputs(windows, Some(&outputs)).expect("parse");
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
        assert_eq!(frame.bounds(), (0, 0, 5120, 1440));
        assert_eq!(frame.scale, 1.5);
        assert_eq!(frame.outputs.len(), 2);
        assert!(desktop_frame_from_outputs(&[]).is_err());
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

    /// The logical size of a copy of an 820x712 window on an output at `scale`.
    fn copied(scale: f64, pixels: (u32, u32)) -> (u32, u32) {
        let outputs = json!([{
            "name": "eDP-1", "enabled": true, "scale": scale,
            "logical_size": {"width": 1280, "height": 720}
        }]);
        let windows = json!([{
            "id": "c40ed41387f0e7ced340116ce3340689", "pid": 101, "output": "eDP-1",
            "x": 22, "y": 6, "w": 820, "h": 712, "visible": true
        }]);
        let parsed = parse_windows_with_outputs(windows, Some(&outputs)).expect("parse");
        let Surface::Umbriel { scale, .. } = parsed[0].surface else {
            panic!("not an Umbriel window");
        };
        logical_size(pixels, scale)
    }

    #[test]
    fn window_capture_is_measured_by_its_output_scale() {
        // Umbriel rounds the scaled size up.
        for (scale, physical) in [
            (1.0, (820, 712)),
            (1.25, (1025, 890)),
            (1.5, (1230, 1068)),
            (1.600000023841858, (1313, 1140)),
        ] {
            assert_eq!(copied(scale, physical), (820, 712), "scale {scale}");
        }
    }

    #[test]
    fn popup_past_the_window_edge_counts_in_the_capture_size() {
        // The same window with a menu that ends 100 pixels below it.
        assert_eq!(copied(1.0, (820, 812)), (820, 812));
        assert_eq!(copied(1.5, (1230, 1218)), (820, 812));
    }
}

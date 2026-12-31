// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Sway metadata and focus over the native i3-ipc socket.
//!
//! The wlroots foreign-toplevel protocol exposes titles and app ids, but not
//! process ids or geometry. Sway's IPC tree supplies those missing fields and
//! a compositor-stable container id. Each request opens a connection to
//! `SWAYSOCK`, checks that its peer is the process serving `WAYLAND_DISPLAY`,
//! and finishes by its deadline. Other compositors, or a socket that fails
//! that check, return no data.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use super::compositor::{focus_in_tree, focused_pid, Focused, Listing, WaylandCompositor};
use super::compositor_peer::declares_desktop;
use super::foreign_toplevel::list_windows_with_sway;
use super::windows::foreign_windows;
use crate::input::Request;
use crate::routes::{Backend, Outcome};
use crate::wayland_display::IpcCompositor::Sway;
use cua_driver_core::desktop_state::foreground::operation_deadline;

const MAGIC: &[u8; 6] = b"i3-ipc";
const RUN_COMMAND: u32 = 0;
const GET_OUTPUTS: u32 = 3;
const GET_TREE: u32 = 4;
const QUERY_CAP: Duration = Duration::from_secs(1);
const MAX_REPLY_BYTES: usize = 16 * 1024 * 1024;

fn frame(kind: u32, payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(14 + payload.len());
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&(payload.len() as u32).to_ne_bytes());
    bytes.extend_from_slice(&kind.to_ne_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

fn read_reply_with(
    kind: u32,
    mut read_exact: impl FnMut(&mut [u8]) -> Result<()>,
) -> Result<Vec<u8>> {
    let mut header = [0u8; 14];
    read_exact(&mut header).context("Sway IPC reply unavailable")?;
    if &header[..6] != MAGIC {
        bail!("Sway IPC reply has no i3-ipc header");
    }
    let length = u32::from_ne_bytes(header[6..10].try_into()?) as usize;
    if u32::from_ne_bytes(header[10..14].try_into()?) != kind {
        bail!("Sway IPC replied to a different request");
    }
    if length > MAX_REPLY_BYTES {
        bail!("Sway IPC reply exceeds size limit");
    }
    let mut payload = vec![0u8; length];
    read_exact(&mut payload).context("Sway IPC reply truncated")?;
    Ok(payload)
}

#[cfg(test)]
fn read_reply(stream: &mut impl Read, kind: u32) -> Result<Vec<u8>> {
    read_reply_with(kind, |buf| Ok(stream.read_exact(buf)?))
}

fn read_exact_until(stream: &mut UnixStream, buf: &mut [u8], deadline: Instant) -> Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        stream.set_read_timeout(Some(Sway.remaining(deadline)?))?;
        match stream.read(&mut buf[filled..]) {
            Ok(0) => bail!("Sway IPC closed the connection"),
            Ok(n) => filled += n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn write_all_until(stream: &mut UnixStream, mut data: &[u8], deadline: Instant) -> Result<()> {
    while !data.is_empty() {
        stream.set_write_timeout(Some(Sway.remaining(deadline)?))?;
        match stream.write(data) {
            Ok(0) => bail!("Sway IPC closed the connection"),
            Ok(n) => data = &data[n..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn read_reply_until(stream: &mut UnixStream, kind: u32, deadline: Instant) -> Result<Vec<u8>> {
    read_reply_with(kind, |buf| read_exact_until(stream, buf, deadline))
}

/// Send one `kind` request over a newly attested `SWAYSOCK` connection and
/// read its reply by `deadline`.
fn request(kind: u32, payload: &[u8], deadline: Instant) -> Result<Vec<u8>> {
    let path = std::env::var_os("SWAYSOCK").context("missing SWAYSOCK")?;
    let ipc = Sway.connect(std::path::Path::new(&path), deadline);
    let mut stream = Sway.checked(ipc, declares_desktop("sway"), deadline)?;
    write_all_until(&mut stream, &frame(kind, payload), deadline)?;
    read_reply_until(&mut stream, kind, deadline)
}

#[derive(Deserialize)]
struct CommandOutcome {
    success: bool,
    #[serde(default)]
    error: Option<String>,
}

fn command_outcome(command: &str, reply: &[u8]) -> Result<()> {
    let outcomes: Vec<CommandOutcome> =
        serde_json::from_slice(reply).context("invalid Sway command reply")?;
    if outcomes.is_empty() {
        bail!("Sway ran no command for `{command}`");
    }
    if let Some(failed) = outcomes.iter().find(|outcome| !outcome.success) {
        bail!(
            "Sway refused `{command}`: {}",
            failed.error.as_deref().unwrap_or("no reason given")
        );
    }
    Ok(())
}

fn tree(deadline: Instant) -> Result<Vec<Window>> {
    parse_tree(&request(GET_TREE, b"", deadline)?).context("invalid Sway IPC tree")
}

#[derive(Clone, Debug, Default, Deserialize)]
struct Rect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct WindowProperties {
    class: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct Node {
    id: u64,
    // Sway sends `null` for the name of an unnamed container and for the app
    // id of an Xwayland window, whose class it then sends over
    // foreign-toplevel as the app id.
    name: Option<String>,
    app_id: Option<String>,
    window_properties: Option<WindowProperties>,
    pid: Option<u32>,
    #[serde(default)]
    rect: Rect,
    #[serde(default)]
    window_rect: Rect,
    #[serde(default)]
    deco_rect: Rect,
    #[serde(default)]
    focused: bool,
    #[serde(default = "default_visible")]
    visible: bool,
    #[serde(default)]
    fullscreen_mode: i32,
    #[serde(default)]
    nodes: Vec<Node>,
    #[serde(default)]
    floating_nodes: Vec<Node>,
}

fn default_visible() -> bool {
    true
}

use super::window_tree::{self, Surface, Window};

fn collect(node: Node, windows: &mut Vec<Window>) {
    if let Some(pid) = node.pid {
        let title = node.name.unwrap_or_default();
        let app_id = node
            .app_id
            .or_else(|| node.window_properties?.class)
            .unwrap_or_default();
        if !title.is_empty() || !app_id.is_empty() {
            // Sway normally reports the client surface origin in
            // `window_rect`. Some server-decorated Wayland clients instead
            // leave that origin at zero and expose the title-bar inset only
            // through `deco_rect`; use it as the content origin in that shape.
            let inferred_top_inset = if node.window_rect.height > 0 {
                node.rect
                    .height
                    .saturating_sub(node.window_rect.height)
                    .max(0)
            } else {
                0
            };
            let content_y = if node.window_rect.y != 0 {
                node.window_rect.y
            } else {
                node.deco_rect
                    .y
                    .saturating_add(node.deco_rect.height.max(0))
                    .max(inferred_top_inset)
            };
            windows.push(Window {
                id: node.id,
                pid,
                title,
                app_id,
                x: node.rect.x,
                y: node.rect.y,
                width: node.rect.width.max(0) as u32,
                height: node.rect.height.max(0) as u32,
                surface: Surface::Sway {
                    content: (node.window_rect.x, content_y),
                },
                focused: node.focused,
                visible: node.visible,
                fullscreen: node.fullscreen_mode != 0,
            });
        }
    }
    for child in node.nodes.into_iter().chain(node.floating_nodes) {
        collect(child, windows);
    }
}

fn parse_tree(bytes: &[u8]) -> Option<Vec<Window>> {
    let root: Node = serde_json::from_slice(bytes).ok()?;
    let mut windows = Vec::new();
    collect(root, &mut windows);
    Some(windows)
}

/// Query Sway's IPC window tree when `SWAYSOCK` is set and belongs to this
/// session's compositor.
///
/// Returns `Ok(None)` when `SWAYSOCK` is unset (and Sway was not previously
/// recognized) or definitively refers to a different/stale compositor.
/// Returns `Err` when an active, declared (`XDG_CURRENT_DESKTOP=sway`), or
/// previously recognized Sway IPC query fails.
pub fn list_windows_checked() -> Result<Option<Vec<Window>>> {
    if Sway.known() == Some(false) {
        return Ok(None);
    }
    if std::env::var_os("SWAYSOCK").is_none_or(|s| s.is_empty()) {
        anyhow::ensure!(
            Sway.known() != Some(true),
            "Sway IPC socket unavailable after session recognition"
        );
        return Ok(None);
    }
    match tree(operation_deadline(QUERY_CAP)) {
        Err(_) if Sway.known() == Some(false) => Ok(None),
        result => result.map(Some),
    }
}

pub fn list_windows() -> Option<Vec<Window>> {
    list_windows_checked().ok().flatten()
}

/// The focused container's PID and id by `deadline`, `None` when no window
/// has focus.
pub fn focused(deadline: Instant) -> Result<Option<(u32, u64)>> {
    Ok(window_tree::focused(&tree(deadline)?))
}

/// Focus exact container `id` of `pid` and read the focus back by
/// `deadline`.
pub fn focus(pid: u32, id: u64, deadline: Instant) -> Result<()> {
    let command = format!("[con_id={id}] focus");
    request(RUN_COMMAND, command.as_bytes(), deadline)
        .and_then(|reply| command_outcome(&command, &reply))
        .with_context(|| format!("Sway refused to focus exact container {id}"))?;
    if !cua_driver_core::desktop_state::foreground::confirm_focus(deadline, (pid, id), focused) {
        bail!("Sway did not confirm focus on exact container {id}");
    }
    Ok(())
}

#[derive(Deserialize)]
struct SwayOutput {
    name: String,
    #[serde(default)]
    active: bool,
    #[serde(default = "default_visible")]
    dpms: bool,
    #[serde(default)]
    focused: bool,
    #[serde(default)]
    primary: bool,
}

fn parse_preferred_output(bytes: &[u8]) -> Option<String> {
    let outputs: Vec<SwayOutput> = serde_json::from_slice(bytes).ok()?;
    let active: Vec<&SwayOutput> = outputs
        .iter()
        .filter(|output| output.active && !output.name.trim().is_empty())
        .collect();
    let candidates: Vec<&SwayOutput> = if active.iter().any(|output| output.dpms) {
        active.into_iter().filter(|output| output.dpms).collect()
    } else {
        active
    };
    candidates
        .iter()
        .find(|output| output.focused)
        .or_else(|| candidates.iter().find(|output| output.primary))
        .or_else(|| candidates.first())
        .map(|output| output.name.clone())
}

/// Best active output name for single-output video recording: focused, else
/// primary, else the first awake active output reported by Sway IPC.
pub fn preferred_output_name() -> Option<String> {
    if Sway.known() == Some(false) {
        return None;
    }
    if std::env::var_os("SWAYSOCK").is_none_or(|s| s.is_empty()) {
        return None;
    }
    let reply = request(GET_OUTPUTS, b"", operation_deadline(QUERY_CAP)).ok()?;
    parse_preferred_output(&reply)
}

fn configured() -> bool {
    std::env::var_os("SWAYSOCK").is_some()
}

/// Sway as a [`WaylandCompositor`]: its tree supplies window ids, processes
/// and places; input and capture are the generic wlroots protocols.
pub(super) struct Adapter;

impl WaylandCompositor for Adapter {
    fn detect(&self) -> bool {
        !matches!(list_windows_checked(), Ok(None))
    }

    fn list_windows(&self, pid: Option<u32>) -> Outcome<Listing> {
        let listing = || {
            let Some(sway) =
                list_windows_checked().context("Sway IPC window enumeration unavailable")?
            else {
                return Ok(None);
            };
            let windows = list_windows_with_sway(&sway)
                .context("Sway/wlroots window enumeration unavailable")?;
            anyhow::Ok(Some((foreign_windows(windows, pid, Backend::Sway), None)))
        };
        Outcome::optional(listing())
    }

    fn window_pid(&self, id: u64) -> Outcome<Option<u32>> {
        Outcome::when(configured(), || {
            let windows = list_windows().unwrap_or_default();
            Ok(windows.iter().find(|w| w.id == id).map(|w| w.pid))
        })
    }

    fn focused_pid(&self) -> Outcome<Option<u32>> {
        Outcome::when(configured(), || Ok(focused_pid(focused)))
    }

    fn preferred_output(&self) -> Option<String> {
        preferred_output_name()
    }

    fn focus(
        &self,
        req: Request<'_>,
        target: cua_driver_core::desktop_state::Window,
    ) -> Outcome<Focused> {
        match list_windows_checked() {
            Ok(None) => Outcome::NotApplicable,
            Ok(Some(windows)) => focus_in_tree(req, target, &windows, focused, focus),
            Err(_) => Outcome::Done(Focused::NotListed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_reject_foreign_headers() {
        let framed = frame(GET_TREE, b"{}");
        assert_eq!(&framed[..6], MAGIC);
        assert_eq!(read_reply(&mut &framed[..], GET_TREE).unwrap(), b"{}");
        assert!(read_reply(&mut &framed[..], RUN_COMMAND).is_err());
        assert!(read_reply(&mut &framed[..framed.len() - 1], GET_TREE).is_err());
        let mut foreign = framed.clone();
        foreign[0] = b'x';
        assert!(read_reply(&mut &foreign[..], GET_TREE).is_err());
        let mut oversized = frame(GET_TREE, b"");
        oversized[6..10].copy_from_slice(&(MAX_REPLY_BYTES as u32 + 1).to_ne_bytes());
        assert!(read_reply(&mut &oversized[..], GET_TREE).is_err());
    }

    #[test]
    fn a_command_succeeds_only_when_every_outcome_succeeds() {
        assert!(command_outcome("focus", br#"[{"success":true}]"#).is_ok());
        let refused = command_outcome(
            "focus",
            br#"[{"success":true},{"success":false,"error":"No matching node"}]"#,
        )
        .unwrap_err();
        assert!(refused.to_string().contains("No matching node"));
        assert!(command_outcome("focus", b"[]").is_err());
        assert!(command_outcome("focus", b"not json").is_err());
    }

    #[test]
    fn parses_nested_and_floating_windows() {
        let tree = br#"{
          "id": 1,
          "nodes": [{
            "id": 2,
            "nodes": [{
              "id": 10,
              "name": "Editor",
              "app_id": "org.example.Editor",
              "pid": 123,
              "rect": {"x": 20, "y": 30, "width": 800, "height": 600},
              "window_rect": {"x": 0, "y": 47, "width": 800, "height": 553},
              "focused": true,
              "visible": true,
              "fullscreen_mode": 1
            }],
            "floating_nodes": [{
              "id": 11,
              "name": "Dialog",
              "pid": 124,
              "rect": {"x": 100, "y": 120, "width": 300, "height": 200}
            }]
          }]
        }"#;
        let windows = parse_tree(tree).expect("parse Sway tree");
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].pid, 123);
        assert_eq!((windows[0].x, windows[0].y), (20, 30));
        assert_eq!(windows[0].surface, Surface::Sway { content: (0, 47) });
        assert!(windows[0].focused);
        assert!(windows[0].fullscreen);
        assert_eq!(windows[1].title, "Dialog");
    }

    #[test]
    fn decoration_height_fills_zero_window_content_origin() {
        let tree = br#"{
          "id": 1,
          "nodes": [{
            "id": 10,
            "name": "Tauri",
            "app_id": "cua-test-harness",
            "pid": 123,
            "rect": {"x": 0, "y": 0, "width": 940, "height": 780},
            "window_rect": {"x": 0, "y": 0, "width": 940, "height": 733},
            "deco_rect": {"x": 0, "y": 0, "width": 940, "height": 47}
          }]
        }"#;
        let windows = parse_tree(tree).expect("parse decorated Sway tree");
        assert_eq!(windows[0].surface, Surface::Sway { content: (0, 47) });
    }

    #[test]
    fn outer_client_height_delta_fills_missing_decoration_metadata() {
        let tree = br#"{
          "id": 1,
          "nodes": [{
            "id": 10,
            "name": "Tauri",
            "app_id": "cua-test-harness",
            "pid": 123,
            "rect": {"x": 0, "y": 0, "width": 940, "height": 780},
            "window_rect": {"x": 0, "y": 0, "width": 940, "height": 733},
            "deco_rect": {"x": 0, "y": 0, "width": 0, "height": 0}
          }]
        }"#;
        let windows = parse_tree(tree).expect("parse Sway tree with implicit decoration");
        assert_eq!(windows[0].surface, Surface::Sway { content: (0, 47) });
    }

    #[test]
    fn parses_tree_with_null_app_id_name_and_xwayland_window_properties() {
        let tree = br#"{
          "id": 1,
          "name": "root",
          "nodes": [{
            "id": 2,
            "name": null,
            "app_id": null,
            "nodes": [
              {
                "id": 10,
                "name": "Terminal",
                "app_id": "foot",
                "pid": 100,
                "rect": {"x": 0, "y": 0, "width": 800, "height": 600},
                "window_rect": {"x": 0, "y": 0, "width": 800, "height": 600},
                "focused": true,
                "visible": true
              },
              {
                "id": 11,
                "name": "XTerm",
                "app_id": null,
                "window_properties": {
                  "class": "XTerm",
                  "instance": "xterm",
                  "title": "XTerm"
                },
                "pid": 200,
                "rect": {"x": 800, "y": 0, "width": 640, "height": 480},
                "window_rect": {"x": 0, "y": 24, "width": 640, "height": 456},
                "focused": false,
                "visible": true
              }
            ],
            "floating_nodes": []
          }]
        }"#;
        let windows = parse_tree(tree).expect("parse Sway tree containing null fields");
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].app_id, "foot");
        assert_eq!(windows[0].pid, 100);
        assert_eq!(windows[1].id, 11);
        assert_eq!(windows[1].pid, 200);
        assert_eq!(windows[1].title, "XTerm");
        assert_eq!(windows[1].app_id, "XTerm");
    }

    #[test]
    fn preferred_output_prefers_focused_then_primary_then_first_active() {
        let focused = br#"[
            {"name": "HDMI-A-1", "active": false, "focused": true, "primary": true},
            {"name": "DP-1", "active": true, "focused": false, "primary": true},
            {"name": "DP-2", "active": true, "focused": true, "primary": false}
        ]"#;
        assert_eq!(parse_preferred_output(focused), Some("DP-2".to_owned()));

        let primary = br#"[
            {"name": "DP-1", "active": true, "focused": false, "primary": false},
            {"name": "DP-2", "active": true, "focused": false, "primary": true}
        ]"#;
        assert_eq!(parse_preferred_output(primary), Some("DP-2".to_owned()));

        let first_active = br#"[
            {"name": "HDMI-A-1", "active": false},
            {"name": "HEADLESS-1", "active": true},
            {"name": "HEADLESS-2", "active": true}
        ]"#;
        assert_eq!(
            parse_preferred_output(first_active),
            Some("HEADLESS-1".to_owned())
        );

        let dpms_standby = br#"[
            {"name": "DP-1", "active": true, "dpms": false, "focused": true},
            {"name": "DP-2", "active": true, "dpms": true, "focused": false}
        ]"#;
        assert_eq!(
            parse_preferred_output(dpms_standby),
            Some("DP-2".to_owned())
        );

        let all_standby = br#"[
            {"name": "DP-1", "active": true, "dpms": false, "focused": false},
            {"name": "DP-2", "active": true, "dpms": false, "focused": true}
        ]"#;
        assert_eq!(parse_preferred_output(all_standby), Some("DP-2".to_owned()));
    }

    #[test]
    fn partial_sway_reply_respects_total_deadline() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let reply = frame(GET_OUTPUTS, br#"[{"name":"DP-1","active":true}]"#);
        let peer = std::thread::spawn(move || {
            let _ = server.write_all(&reply[..6]);
            std::thread::sleep(Duration::from_millis(120));
            let _ = server.write_all(&reply[6..14]);
            std::thread::sleep(Duration::from_millis(600));
            let _ = server.write_all(&reply[14..]);
        });

        let started = Instant::now();
        let deadline = started + Duration::from_millis(250);
        let result = read_reply_until(&mut client, GET_OUTPUTS, deadline);
        assert!(result.is_err(), "partial trickled reply should time out");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "read_reply_until exceeded deadline: {:?}",
            started.elapsed()
        );
        let _ = peer.join();
    }
}

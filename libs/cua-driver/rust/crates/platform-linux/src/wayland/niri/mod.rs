// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! niri identity, geometry and focus over niri's IPC socket.
//!
//! Window ids are niri's own window ids. Every IPC connection is attested:
//! the `NIRI_SOCKET` peer and the `WAYLAND_DISPLAY` peer must both be the
//! compositor process first recognised for this driver process. Once niri is
//! recognised, an IPC failure refuses instead of falling back to the generic
//! wlr-foreign-toplevel title join, which would lose the niri id namespace.
//!
//! niri reports a position only for a window in the workspace view
//! (`tile_pos_in_workspace_view`). Since niri#4711 (after 26.04) that
//! includes tiled windows while they intersect the view, so window capture
//! and window-coordinate pointer input work on them too. On releases before
//! that, both refuse a tiled window unless niri offers per-toplevel capture
//! (niri#4599); the desktop scope reaches it with pixels of the output.
//!
//! Pointer input and window capture first wait, a few short reads at most,
//! for two consecutive reads that agree on the target, then check the layout
//! as niri reports it again during the action ([`PointerGate`]). Nothing keeps a
//! history of layout changes: a `get_desktop_state` screenshot is not proven
//! fresh when desktop-scope input uses its pixels, a move away and back
//! between two reads is not seen, and IPC positions omit niri's animation
//! offset, so a window still animating is checked at its destination.

use anyhow::{anyhow, bail, Context, Result};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::compositor_peer::peer_pid;
use cua_driver_core::desktop_state::foreground::{
    confirm, newer_choice, operation_deadline, reach, settled, Miss, Point, SETTLE_CAP,
};
use cua_driver_core::os::Monitor;

use super::frame::{valid_dimensions, DesktopFrame, DesktopSnapshot, FrameOutput};
use super::gate::{AimedPoint, InputGate, PointerTarget};
use super::geometry::Rect;
use crate::foreign_toplevel_pid::sole;
use crate::routes::Backend;
mod adapter;
mod capture;
mod focus;
mod gate;
mod ipc;
pub(super) mod keyboard;
mod scene;
#[cfg(test)]
pub(crate) mod test_support;

pub(super) use self::adapter::Adapter;
pub use self::ipc::is_session;
#[cfg(test)]
pub(crate) use self::keyboard::call_budget as keyboard_budget;
#[cfg(test)]
use self::test_support::*;
pub(crate) use self::{capture::*, focus::*, gate::*, ipc::*, scene::*};

// ── Observation ──────────────────────────────────────────────────────────────

pub fn list_windows() -> Result<Vec<Window>> {
    ipc().scene()?.windows()
}

pub fn window_for_id(id: u64) -> Result<Window> {
    ipc().scene()?.window(id)
}

/// The process's only niri window. A process with several windows needs an
/// exact window id; none is guessed.
pub fn window_for_pid(pid: u32) -> Option<Window> {
    let windows = list_windows().ok()?.into_iter();
    sole(windows.filter(|window| window.pid == Some(pid)))
}

/// The window a pid-only keyboard action means: the pid's on-screen window
/// focused most recently (the focused one first). This is focus recency,
/// not stacking, so it is used only to pick a keyboard target.
pub fn window_in_use(pid: u32) -> Option<u64> {
    pick_window_in_use(&list_windows().ok()?, pid)
}

fn pick_window_in_use(windows: &[Window], pid: u32) -> Option<u64> {
    windows
        .iter()
        .filter(|window| window.pid == Some(pid) && window.on_screen)
        .max_by_key(|window| window.focus_rank)
        .map(|window| window.id)
}

pub fn version() -> Result<String> {
    ipc().query(Request::Version)
}

/// Pointer space for `motion_absolute`: `(origin_x, origin_y, width, height)`.
/// Only outputs are queried: the gate rechecks this inside a double click.
pub fn pointer_space() -> Result<(i32, i32, u32, u32)> {
    pointer_space_of(&ipc().query(Request::Outputs)?)
}

/// The desktop frame (the single output's logical rectangle) and the pointer
/// layout, from one snapshot.
pub fn desktop_snapshot() -> Result<DesktopSnapshot> {
    desktop_snapshot_in(&ipc().scene()?)
}

fn desktop_snapshot_in(scene: &Scene) -> Result<DesktopSnapshot> {
    Ok(DesktopSnapshot {
        frame: screen_frame_in(scene)?,
        pointer: Some(scene.pointer_space()?),
    })
}

fn frame_output(output: &IpcOutput, logical: &IpcLogical) -> FrameOutput {
    FrameOutput {
        name: output.name.clone(),
        scale: logical.scale,
        x: logical.x,
        y: logical.y,
        width: logical.width,
        height: logical.height,
    }
}

/// Every enabled output's logical rectangle, and their bounding box with the
/// largest scale, as Hyprland reports its frame. Desktop scope uses this
/// frame: the capture composes every output and a point must land on one of
/// them, not in a gap.
fn screen_frame_in(scene: &Scene) -> Result<DesktopFrame> {
    let outputs = scene
        .laid_out()
        .into_iter()
        .map(|(output, logical)| Ok(frame_output(output, logical.checked()?)))
        .collect::<Result<Vec<_>>>()?;
    Backend::Niri.desktop_frame(outputs)
}

pub fn screen_report() -> Result<(DesktopFrame, Vec<Monitor>)> {
    Ok(screen_frame_in(&ipc().scene()?)?.screen_report())
}

pub fn output_transforms() -> Result<HashMap<String, u32>> {
    ipc()
        .scene()?
        .laid_out()
        .into_iter()
        .map(|(output, logical)| Ok((output.name.clone(), transform_code(&logical.transform)?)))
        .collect()
}

/// Best enabled output name for single-output video recording: the output of
/// the focused workspace, else an active workspace, else the first enabled
/// output in the layout.
pub fn preferred_output_name() -> Option<String> {
    let mut ipc = ipc();
    let deadline = operation_deadline(QUERY_TIMEOUT);
    let workspaces: Vec<IpcWorkspace> = ipc.query_until(Request::Workspaces, deadline).ok()?;
    let outputs: BTreeMap<String, IpcOutput> = ipc.query_until(Request::Outputs, deadline).ok()?;
    preferred_output_from(&workspaces, &outputs)
}

fn is_enabled_output(outputs: &BTreeMap<String, IpcOutput>, name: &str) -> bool {
    !name.trim().is_empty()
        && outputs
            .get(name)
            .is_some_and(|output| output.logical.is_some() && !output.name.trim().is_empty())
}

fn preferred_output_from(
    workspaces: &[IpcWorkspace],
    outputs: &BTreeMap<String, IpcOutput>,
) -> Option<String> {
    if let Some(name) = workspaces
        .iter()
        .filter(|ws| ws.is_focused)
        .filter_map(|ws| ws.output.as_deref())
        .find(|name| is_enabled_output(outputs, name))
    {
        return Some(outputs[name].name.clone());
    }
    if let Some(name) = workspaces
        .iter()
        .filter(|ws| ws.is_active)
        .filter_map(|ws| ws.output.as_deref())
        .find(|name| is_enabled_output(outputs, name))
    {
        return Some(outputs[name].name.clone());
    }
    outputs
        .values()
        .filter(|output| output.logical.is_some() && !output.name.trim().is_empty())
        .map(|output| output.name.clone())
        .next()
}

/// Doctor note for a configured or discovered niri session, including
/// the compositor version and the single-output limit.
pub fn health_note() -> Option<String> {
    if !is_session() {
        if std::env::var_os("NIRI_SOCKET").is_none_or(|socket| socket.is_empty()) {
            return None;
        }
        return Some(inactive_health(probe(operation_deadline(QUERY_TIMEOUT))));
    }
    if let Err(reason) = crate::wayland_display::IpcCompositor::Niri.peer() {
        return Some(format!(
            "niri: {reason:#}; niri window ids, focus and geometry refuse."
        ));
    }
    let version = version().unwrap_or_else(|error| format!("version unavailable: {error:#}"));
    Some(describe_health(
        &version,
        ipc().scene().map(|scene| scene.laid_out().len()),
    ))
}

fn inactive_health(result: Result<()>) -> String {
    match result {
        Err(reason) => format!(
            "niri: NIRI_SOCKET is not this session's compositor ({reason}); niri window ids, \
             focus and geometry are off."
        ),
        Ok(()) => "niri: NIRI_SOCKET is this session's niri, but this process \
             does not use the niri adapter (inject mode or the native Wayland backend is off)."
            .to_owned(),
    }
}

fn describe_health(version: &str, outputs: Result<usize>) -> String {
    match outputs {
        Ok(1) => format!("niri {version}: IPC attested to WAYLAND_DISPLAY."),
        Ok(count) => format!(
            "niri {version}: IPC attested to WAYLAND_DISPLAY; window-coordinate input \
             refuses because {count} outputs are enabled (window capture and desktop scope \
             are supported)."
        ),
        Err(error) => format!(
            "niri {version}: IPC attested to WAYLAND_DISPLAY; the output layout is \
             unavailable: {error:#}."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    // ── Placement ───────────────────────────────────────────────────────────

    #[test]
    fn the_focused_then_most_recently_focused_window_ranks_highest() {
        // A main window focused at 805 s and its floating dialog at 804 s.
        let main = tiled(5, 1, (402.0, 448.0));
        let mut dialog = floating(7, 1, (100.0, 60.0), (300, 200));
        let rank = |windows: Vec<Value>, id| one_output(windows).window(id).unwrap().focus_rank;
        assert!(
            rank(vec![main.clone(), dialog.clone()], 5)
                > rank(vec![main.clone(), dialog.clone()], 7)
        );
        dialog["is_focused"] = json!(true);
        assert!(rank(vec![main.clone(), dialog.clone()], 7) > rank(vec![main, dialog], 5));
    }

    #[test]
    fn a_pid_only_keyboard_action_goes_to_the_window_in_use() {
        // A main window focused at 805 s and its focused floating dialog.
        let main = tiled(5, 1, (402.0, 448.0));
        let mut dialog = floating(7, 1, (100.0, 60.0), (300, 200));
        dialog["pid"] = json!(105);
        dialog["is_focused"] = json!(true);
        let mut scene = one_output(vec![main, dialog]);
        scene.workspaces[0].active_window_id = Some(5);
        let windows = scene.windows().unwrap();
        assert_eq!(pick_window_in_use(&windows, 105), Some(7));
        assert_eq!(pick_window_in_use(&windows, 999), None);
    }

    #[test]
    fn desktop_snapshot_spans_every_output() {
        let one = scene(
            vec![],
            vec![],
            vec![output("DP-2", 100, 50, (1280, 720), 1.5, "Normal")],
            false,
        );
        let snapshot = desktop_snapshot_in(&one).unwrap();
        assert_eq!(
            (
                snapshot.frame.x,
                snapshot.frame.y,
                snapshot.frame.width,
                snapshot.frame.height
            ),
            (100, 50, 853, 480)
        );
        assert_eq!(snapshot.frame.scale, 1.5);
        assert_eq!(snapshot.pointer, Some((100, 50, 854, 480)));
        let two = scene(
            vec![],
            vec![],
            vec![
                output("DP-1", 0, 0, (1920, 1080), 1.0, "Normal"),
                output("DP-2", 1920, 0, (1920, 1080), 1.0, "Normal"),
            ],
            false,
        );
        let snapshot = desktop_snapshot_in(&two).unwrap();
        assert_eq!(
            (
                snapshot.frame.x,
                snapshot.frame.y,
                snapshot.frame.width,
                snapshot.frame.height
            ),
            (0, 0, 3840, 1080)
        );
        assert_eq!(snapshot.frame.outputs.len(), 2);
        assert_eq!(snapshot.frame.outputs[1].name, "DP-2");
    }

    #[test]
    fn screen_size_spans_every_output_with_the_largest_scale() {
        let two = scene(
            vec![],
            vec![],
            vec![
                output("DP-1", 0, 0, (1920, 1080), 1.0, "Normal"),
                output("DP-2", 1920, 0, (2560, 1440), 2.0, "Normal"),
            ],
            false,
        );
        let frame = screen_frame_in(&two).unwrap();
        assert_eq!(
            (frame.x, frame.y, frame.width, frame.height, frame.scale),
            (0, 0, 3200, 1080, 2.0)
        );
        assert_eq!(frame.outputs.len(), 2);
    }

    #[test]
    fn screen_frame_refuses_a_bounding_box_too_large_to_compose() {
        let sparse = scene(
            vec![],
            vec![],
            vec![
                output("DP-1", 0, 0, (1920, 1080), 1.0, "Normal"),
                output("DP-2", 60000, 60000, (1920, 1080), 1.0, "Normal"),
            ],
            false,
        );
        assert!(screen_frame_in(&sparse)
            .unwrap_err()
            .to_string()
            .contains("too large for one desktop frame"));
    }

    #[test]
    fn health_note_states_attestation_and_the_single_output_limit() {
        assert_eq!(
            describe_health("26.04 (8ed0da4)", Ok(1)),
            "niri 26.04 (8ed0da4): IPC attested to WAYLAND_DISPLAY."
        );
        assert!(describe_health("26.04", Ok(2))
            .contains("window-coordinate input refuses because 2 outputs are enabled"));
        assert_eq!(
            inactive_health(Err(anyhow!(
                "NIRI_SOCKET is served by pid 1 but WAYLAND_DISPLAY by pid 2"
            ))),
            "niri: NIRI_SOCKET is not this session's compositor (NIRI_SOCKET is served by pid 1 \
             but WAYLAND_DISPLAY by pid 2); niri window ids, focus and geometry are off."
        );
        assert!(inactive_health(Ok(())).starts_with(
            "niri: NIRI_SOCKET is this session's niri, but this process does not use"
        ));
    }

    #[test]
    fn preferred_output_picks_focused_workspace_and_skips_disabled_outputs() {
        let mut disabled = output("HDMI-A-1", 0, 0, (1920, 1080), 1.0, "Normal");
        disabled["logical"] = Value::Null;
        let focused = scene(
            vec![],
            vec![
                json!({"id": 1, "idx": 1, "name": null, "output": "HDMI-A-1", "is_urgent": false,
                    "is_active": true, "is_focused": true, "active_window_id": null}),
                json!({"id": 2, "idx": 2, "name": null, "output": "DP-1", "is_urgent": false,
                    "is_active": true, "is_focused": false, "active_window_id": null}),
                workspace(3, "DP-2", true, None),
            ],
            vec![
                disabled,
                output("DP-1", 0, 0, (1920, 1080), 1.0, "Normal"),
                output("DP-2", 1920, 0, (2560, 1440), 1.0, "Normal"),
            ],
            false,
        );
        assert_eq!(
            preferred_output_from(&focused.workspaces, &focused.outputs),
            Some("DP-2".to_owned())
        );

        let active_fallback = scene(
            vec![],
            vec![
                json!({"id": 1, "idx": 1, "name": null, "output": "DP-2", "is_urgent": false,
                "is_active": true, "is_focused": false, "active_window_id": null}),
            ],
            vec![
                output("DP-1", 0, 0, (1920, 1080), 1.0, "Normal"),
                output("DP-2", 1920, 0, (2560, 1440), 1.0, "Normal"),
            ],
            false,
        );
        assert_eq!(
            preferred_output_from(&active_fallback.workspaces, &active_fallback.outputs),
            Some("DP-2".to_owned())
        );

        let first_enabled = scene(
            vec![],
            vec![],
            vec![
                output("DP-1", 0, 0, (1920, 1080), 1.0, "Normal"),
                output("DP-2", 1920, 0, (2560, 1440), 1.0, "Normal"),
            ],
            false,
        );
        assert_eq!(
            preferred_output_from(&first_enabled.workspaces, &first_enabled.outputs),
            Some("DP-1".to_owned())
        );
    }
}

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

use super::compositor_peer::{peer_pid, wayland_connection_with_timeout};
use crate::interaction::{self, settled};

mod capture;
mod focus;
mod gate;
mod ipc;
pub(super) mod keyboard;
mod scene;
#[cfg(test)]
mod test_support;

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
    let mut owned = list_windows()
        .ok()?
        .into_iter()
        .filter(|window| window.pid == Some(pid));
    let first = owned.next()?;
    owned.next().is_none().then_some(first)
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

pub(crate) fn validate_move(
    target: &crate::inventory::WindowRecord,
    frame: crate::inventory::Placement,
) -> Result<()> {
    let window = window_for_id(target.key.id)?;
    let placed = window
        .placement
        .as_ref()
        .map_err(|_| crate::inventory::manage::Unsupported("niri window is not placed"))?;
    let area = placed.area;
    let fits = |p: i32, len: u32, origin: i32, total: u32| {
        p >= origin && i64::from(p) + i64::from(len) <= i64::from(origin) + i64::from(total)
    };
    anyhow::ensure!(
        window.floating
            && window.pid == target.info.pid
            && fits(frame.x, frame.width, area.x, area.width)
            && fits(frame.y, frame.height, area.y, area.height),
        crate::inventory::manage::Unsupported(
            "niri requires a floating window within its current output"
        )
    );
    Ok(())
}

pub(crate) fn set_frame(
    target: &crate::inventory::WindowRecord,
    before: crate::inventory::Placement,
    frame: crate::inventory::Placement,
    deadline: Instant,
) -> Result<()> {
    use serde_json::json;
    let id = target.key.id;
    let mut connection = ipc();
    let mut action = |value| -> Result<()> {
        let live = target.refresh()?;
        anyhow::ensure!(
            live.floating && Instant::now() < deadline,
            "niri floating window is no longer available"
        );
        connection.action(value)
    };
    if before.width != frame.width {
        action(json!({"SetWindowWidth":{"id":id,"change":{"SetFixed":frame.width}}}))?;
    }
    if before.height != frame.height {
        action(json!({"SetWindowHeight":{"id":id,"change":{"SetFixed":frame.height}}}))?;
    }
    // A relative adjustment works across outputs with negative origins,
    // server decorations, and non-zero working-area offsets.
    let current = target
        .refresh()?
        .placement
        .context("niri window lost its placement")?;
    let dx = i64::from(frame.x) - i64::from(current.x);
    let dy = i64::from(frame.y) - i64::from(current.y);
    if (dx, dy) != (0, 0) {
        action(
            json!({"MoveFloatingWindow":{"id":id,"x":{"AdjustFixed":dx},"y":{"AdjustFixed":dy}}}),
        )?;
    }
    Ok(())
}

pub fn version() -> Result<String> {
    ipc().query(Request::Version)
}

/// Pointer space for `motion_absolute`: `(origin_x, origin_y, width, height)`.
/// Only outputs are queried: the gate rechecks this inside a double click.
pub fn pointer_space() -> Result<(i32, i32, u32, u32)> {
    pointer_space_of(&ipc().query(Request::Outputs)?)
}

pub(crate) fn layout() -> Result<crate::layout::LayoutSnapshot> {
    desktop_snapshot_in(&ipc().scene()?)
}

fn desktop_snapshot_in(scene: &Scene) -> Result<crate::layout::LayoutSnapshot> {
    use crate::layout::{LayoutSnapshot, Output, Provider};
    let frame = screen_frame_in(scene)?;
    let outputs = scene
        .laid_out()
        .into_iter()
        .map(|(output, logical)| {
            let mode = output
                .current_mode
                .and_then(|index| output.modes.get(index))
                .context("niri output has no active mode")?;
            Ok(Output {
                rect: frame_output(output, logical),
                mode: (mode.width, mode.height),
                scale: logical.scale,
                transform: transform_code(&logical.transform)?,
                powered: true,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let mut snapshot = LayoutSnapshot::new(Provider::Niri, frame, outputs)?;
    snapshot.pointer = Some(scene.pointer_space()?);
    snapshot.composite = snapshot.outputs.len() > 1;
    Ok(snapshot)
}

fn frame_output(output: &IpcOutput, logical: &IpcLogical) -> crate::layout::FrameOutput {
    crate::layout::FrameOutput {
        name: output.name.clone(),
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
fn screen_frame_in(scene: &Scene) -> Result<crate::layout::DesktopFrame> {
    let mut outputs = Vec::new();
    let mut scale: f64 = 0.0;
    for (output, logical) in scene.laid_out() {
        let logical = logical.checked()?;
        scale = scale.max(logical.scale);
        outputs.push(frame_output(output, logical));
    }
    let rects: Vec<Rect> = outputs
        .iter()
        .map(|output| Rect {
            x: output.x,
            y: output.y,
            width: output.width,
            height: output.height,
        })
        .collect();
    let (x, y, width, height) = bounding_box(&rects).context("niri has no enabled output")?;
    // The desktop capture allocates the whole bounding box, gaps included.
    if !valid_dimensions(width, height) {
        bail!(
            "niri's outputs span {width}x{height} logical pixels, too large for one desktop frame"
        );
    }
    Ok(crate::layout::DesktopFrame {
        x,
        y,
        width,
        height,
        scale,
        outputs,
    })
}

/// Compose every output's capture into the bounding-box desktop frame niri
/// reports. Reuse the Hyprland composer: the frame layout and scale rules are
/// the same.
pub fn compose_desktop_capture(frame: &crate::layout::DesktopFrame) -> Result<Vec<u8>> {
    let canvas = super::hyprland::compose_frame(frame, |output| {
        let png = super::niri_capture_output_png(&output.name)?;
        Ok(image::load_from_memory_with_format(&png, image::ImageFormat::Png)?.to_rgba8())
    })?;
    let mut encoded = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(canvas).write_to(&mut encoded, image::ImageFormat::Png)?;
    Ok(encoded.into_inner())
}

/// wl_output transform of every enabled output, by name, for orienting a
/// capture of one of them.
pub fn output_transforms() -> Result<HashMap<String, u32>> {
    ipc()
        .scene()?
        .laid_out()
        .into_iter()
        .map(|(output, logical)| Ok((output.name.clone(), transform_code(&logical.transform)?)))
        .collect()
}

/// Doctor note: `None` without `NIRI_SOCKET`, otherwise whether this process
/// drives niri, its version and the single-output limit.
pub fn health_note() -> Option<String> {
    if crate::session::current()
        .endpoints
        .path("NIRI_SOCKET")
        .is_none()
    {
        return None;
    }
    if !crate::session::native_is(crate::session::Compositor::Niri) {
        return Some(inactive_health(
            probe(None, crate::interaction::operation_deadline(QUERY_TIMEOUT)).0,
        ));
    }
    if let Err(reason) = recognised() {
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

fn inactive_health(attestation: Attestation) -> String {
    match attestation {
        Attestation::Unrelated(reason) | Attestation::Refused(reason) => format!(
            "niri: NIRI_SOCKET is not this session's compositor ({reason}); niri window ids, \
             focus and geometry are off."
        ),
        Attestation::Attested(_) => "niri: NIRI_SOCKET is this session's niri, but this process \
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
            inactive_health(Attestation::Unrelated(
                "NIRI_SOCKET is served by pid 1 but WAYLAND_DISPLAY by pid 2".into()
            )),
            "niri: NIRI_SOCKET is not this session's compositor (NIRI_SOCKET is served by pid 1 \
             but WAYLAND_DISPLAY by pid 2); niri window ids, focus and geometry are off."
        );
        assert!(inactive_health(Attestation::Attested(1)).starts_with(
            "niri: NIRI_SOCKET is this session's niri, but this process does not use"
        ));
    }
}

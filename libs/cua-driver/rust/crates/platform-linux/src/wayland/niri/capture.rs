// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window capture: the output region a niri window occupies, and its capture.

use super::super::capture::{screencopy_output, surface_identity_unproven};
use super::super::ext_screencopy;
use super::super::geometry::{crop_to_rect, fit_window, logical_output_size, rotate};
use super::*;
use crate::capture::pixels;
use cua_driver_core::image_utils::{CapturedImage, RgbaFrame};

// ── Window capture ───────────────────────────────────────────────────────────

/// Where a window is in a single-output display capture, and the output
/// geometry that mapping depends on.
#[derive(Clone, Debug, PartialEq)]
pub struct CapturePlan {
    /// Capture pixels, after the capture is oriented to the logical layout.
    pub pixels: Rect,
    /// The window's logical size, the size of the returned window image.
    pub width: u32,
    pub height: u32,
    /// The output the capture must come from, its logical rectangle and
    /// scale, and the oriented capture's size in pixels.
    pub output: String,
    pub area: Rect,
    pub scale: f64,
    pub transform: u32,
    pub image: (u32, u32),
}

/// An oriented display capture, the output it copied and the transform the
/// buffer was oriented with.
pub struct DisplayCapture {
    pub pixels: image::RgbaImage,
    pub output: String,
    pub transform: u32,
}

/// Window `id`, refused when `pid` names a process other than its owner.
fn owned_window(scene: &Scene, id: u64, pid: Option<u32>) -> Result<Window, &'static str> {
    let window = scene
        .window(id)
        .map_err(|_| "niri reports no such window; refresh list_windows")?;
    if pid.is_some_and(|pid| window.pid != Some(pid)) {
        return Err("niri reports the window belongs to a different process");
    }
    Ok(window)
}

/// The logical size of window `id` before its toplevel is copied, refused
/// as [`capture_plan_in`] refuses a window `pid` does not own.
fn toplevel_capture_size(id: u64, pid: Option<u32>) -> Result<Option<(u32, u32)>, String> {
    let scene = ipc()
        .scene_until(operation_deadline(QUERY_TIMEOUT))
        .map_err(|error| format!("{error:#}"))?;
    owned_window(&scene, id, pid)
        .map(|window| window.size)
        .map_err(str::to_owned)
}

pub(super) fn capture_plan_in(
    scene: &Scene,
    id: u64,
    pid: Option<u32>,
) -> Result<CapturePlan, &'static str> {
    let window = owned_window(scene, id, pid)?;
    let placed = window
        .placement
        .as_ref()
        .map_err(|unplaced| unplaced.reason())?;
    let output = scene
        .outputs
        .get(&placed.output)
        .ok_or("niri reports no output for the window")?;
    let logical = output
        .logical
        .as_ref()
        .ok_or("the window's output is not enabled")?;
    if !placed.rect.inside(&placed.area) {
        return Err("the window extends past its output's edge");
    }
    if placed.overlapped() {
        return Err("another floating window overlaps it, and niri reports no stacking order");
    }
    let mode = output
        .current_mode
        .and_then(|index| output.modes.get(index))
        .ok_or("niri reports no current mode for the output")?;
    let transform =
        transform_code(&logical.transform).map_err(|_| "unknown niri output transform")?;
    let scale = logical.scale;
    // Round only in pixel space: the fractional origin is what niri drew.
    let pixels = Rect::from_f64(
        (placed.origin.0 - f64::from(logical.x)) * scale,
        (placed.origin.1 - f64::from(logical.y)) * scale,
        f64::from(placed.rect.width) * scale,
        f64::from(placed.rect.height) * scale,
    )
    .ok_or("invalid niri window geometry")?;
    Ok(CapturePlan {
        pixels,
        width: placed.rect.width,
        height: placed.rect.height,
        output: output.name.clone(),
        area: placed.area,
        scale,
        transform,
        image: logical_output_size((mode.width, mode.height), transform),
    })
}

/// Capture one placed window by cropping a display capture. The window
/// and its output must read the same before and after the capture; a move
/// away and back between the two reads is not seen. Errors are refusal reasons for
/// `surface_identity_unproven`.
fn capture_window(
    id: u64,
    pid: Option<u32>,
    capture_display: impl FnOnce(Option<&str>) -> Result<DisplayCapture>,
) -> Result<(image::RgbaImage, CapturePlan), String> {
    let mut ipc = ipc();
    capture_window_in(
        |deadline| ipc.scene_until(deadline),
        id,
        pid,
        capture_display,
    )
}

fn capture_window_in(
    mut scene: impl FnMut(Instant) -> Result<Scene>,
    id: u64,
    pid: Option<u32>,
    capture_display: impl FnOnce(Option<&str>) -> Result<DisplayCapture>,
) -> Result<(image::RgbaImage, CapturePlan), String> {
    let mut plan_now = |deadline| -> Result<CapturePlan, String> {
        Ok(capture_plan_in(
            &scene(deadline).map_err(|e| format!("{e:#}"))?,
            id,
            pid,
        )?)
    };
    let plan = settled(
        operation_deadline(SETTLE_CAP),
        &mut plan_now,
        CapturePlan::clone,
        || "the niri window or its output is still changing".to_owned(),
    )?;
    let capture = capture_display(Some(&plan.output)).map_err(|e| format!("{e:#}"))?;
    let now = plan_now(operation_deadline(QUERY_TIMEOUT))?;
    if now != plan {
        return Err("the niri window or its output changed during capture".into());
    }
    if capture.output != plan.output {
        return Err(format!(
            "the display capture copied output {:?}, not the window's output {:?}",
            capture.output, plan.output
        ));
    }
    if capture.transform != plan.transform {
        return Err(format!(
            "the capture was oriented for output transform {}, but the window's output has {}",
            capture.transform, plan.transform
        ));
    }
    if capture.pixels.dimensions() != plan.image {
        return Err(format!(
            "the capture is {}x{} pixels, but niri reports {}x{} for output {:?}",
            capture.pixels.width(),
            capture.pixels.height(),
            plan.image.0,
            plan.image.1,
            plan.output
        ));
    }
    Ok((capture.pixels, plan))
}

/// A niri display capture: only the attested wlroots screencopy, oriented by
/// the copied output's own transform. grim, ext-image-copy and the portal
/// are not tied to the attested compositor or orient differently, so niri
/// never falls back to them.
pub(super) fn display_capture(wanted: Option<&str>) -> Result<DisplayCapture> {
    // Read the transforms on both sides of the copy: a change in between
    // would orient the buffer with a transform it was not taken in.
    let before = output_transforms()?;
    let (frame, output) = screencopy_output(wanted)?;
    let output = output.ok_or_else(|| {
        anyhow!("niri capture needs the wl_output name (wl_output v4) of the copied output")
    })?;
    let transform = output_transforms()?
        .get(&output)
        .copied()
        .ok_or_else(|| anyhow!("niri reports no enabled output {output:?}"))?;
    if before.get(&output) != Some(&transform) {
        bail!("the transform of niri output {output:?} changed during capture");
    }
    let pixels = orient(pixels(CapturedImage::Rgba(frame))?, transform)?;
    Ok(DisplayCapture {
        pixels,
        output,
        transform,
    })
}

/// Copy the window's own toplevel when niri offers that source. Otherwise
/// crop a settled display capture to a placed, unoverlapped window and scale
/// it to the window's logical size, the window-local coordinate frame input
/// uses. A window niri reports no place for refuses.
pub(super) fn window_capture(xid: u64, pid: Option<u32>) -> Result<RgbaFrame> {
    // niri captures a toplevel directly once it ships
    // ext_foreign_toplevel_image_capture_source_manager_v1 (niri #4599,
    // merged for the release after 26.04). The toplevel identifier is the
    // IPC window id, so this is exact: it needs no window position, works
    // for tiled windows, and never changes focus.
    let size = toplevel_capture_size(xid, pid)
        .map_err(|reason| surface_identity_unproven(xid, format!("niri: {reason}")))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    match super::attested_wayland_socket()
        .and_then(|socket| Ok(wayland_client::Connection::from_socket(socket)?))
        .and_then(|conn| {
            ext_screencopy::screenshot_toplevel_on(conn, &xid.to_string(), Some(deadline))
        }) {
        Ok(frame) => {
            tracing::debug!(
                "niri: captured window {xid} through ext-image-copy-capture toplevel source"
            );
            return match size {
                Some(size) => fit_window(frame, size, image::imageops::FilterType::Triangle),
                None => Ok(frame),
            };
        }
        Err(error) => {
            tracing::debug!("niri toplevel capture unavailable; using geometry: {error:#}");
        }
    }
    let (output, plan) = capture_window(xid, pid, display_capture)
        .map_err(|reason| surface_identity_unproven(xid, format!("niri: {reason}")))?;
    let crop = crop_to_rect(output, plan.pixels, &format!("niri window {xid}"))?;
    fit_window(
        crop,
        (plan.width, plan.height),
        image::imageops::FilterType::Triangle,
    )
}

/// Orient output pixels to the logical layout. A nested niri also draws pure
/// horizontal and vertical flips.
fn orient(image: image::RgbaImage, transform: u32) -> Result<image::RgbaImage> {
    match transform {
        0..=3 => rotate(image, transform),
        4 => Ok(image::imageops::flip_horizontal(&image)),
        6 => Ok(image::imageops::flip_vertical(&image)),
        other => bail!("niri output transform {other} is not supported for capture"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Capture plan ────────────────────────────────────────────────────────

    #[test]
    fn crop_maps_global_logical_geometry_to_output_pixels() {
        let scene = scene(
            vec![floating(7, 1, (100.0, 60.0), (300, 200))],
            vec![workspace(1, "DP-2", true, None)],
            vec![output("DP-2", 1000, 40, (1920, 1080), 1.5, "Normal")],
            false,
        );
        assert_eq!(
            capture_plan_in(&scene, 7, Some(107)),
            Ok(CapturePlan {
                pixels: Rect {
                    x: 150,
                    y: 90,
                    width: 450,
                    height: 300
                },
                width: 300,
                height: 200,
                output: "DP-2".into(),
                area: Rect {
                    x: 1000,
                    y: 40,
                    width: 1280,
                    height: 720
                },
                scale: 1.5,
                transform: 0,
                image: (1920, 1080),
            })
        );
    }

    #[test]
    fn owned_window_refuses_another_process_and_an_unknown_id() {
        let scene = one_output(vec![tiled(5, 1, (402.0, 448.0))]);
        assert_eq!(owned_window(&scene, 5, Some(105)).unwrap().id, 5);
        assert_eq!(owned_window(&scene, 5, None).unwrap().id, 5);
        assert_eq!(
            owned_window(&scene, 5, Some(999)).unwrap_err(),
            "niri reports the window belongs to a different process"
        );
        assert_eq!(
            owned_window(&scene, 6, None).unwrap_err(),
            "niri reports no such window; refresh list_windows"
        );
    }

    #[test]
    fn tiled_window_capture_crops_the_output() {
        let scene = one_output(vec![tiled_at(5, 1, (16.0, 16.0), (402.0, 448.0))]);
        assert_eq!(
            capture_plan_in(&scene, 5, Some(105)),
            Ok(CapturePlan {
                // Logical output 853x480 at scale 1.5; the tile starts at 16,16.
                pixels: Rect {
                    x: 24,
                    y: 24,
                    width: 603,
                    height: 672
                },
                width: 402,
                height: 448,
                output: "winit".into(),
                area: Rect {
                    x: 0,
                    y: 0,
                    width: 853,
                    height: 480
                },
                scale: 1.5,
                // one_output's output is Flipped180.
                transform: 6,
                image: (1280, 720),
            })
        );
    }

    #[test]
    fn a_one_physical_pixel_overlap_at_a_fractional_scale_refuses() {
        // At 1.5 the target spans physical x 152..602 and the other tile
        // starts at physical 601. Rounded to logical pixels (101 and 401)
        // they would only touch.
        let scene = one_output(vec![
            floating(7, 1, (152.0 / 1.5, 60.0), (300, 200)),
            floating(8, 1, (601.0 / 1.5, 60.0), (100, 100)),
        ]);
        assert_eq!(
            capture_plan_in(&scene, 7, None),
            Err("another floating window overlaps it, and niri reports no stacking order")
        );
        let placed = placement(&scene, 7).unwrap();
        assert!(placed.hits(400, 100));
        assert!(
            !placed.hits(401, 100),
            "x=401 is also on the tile from 400.667"
        );
    }

    #[test]
    fn crop_keeps_a_pixel_aligned_fractional_origin() {
        // At scale 1.5 niri places a window on physical x=151, which IPC
        // reports as logical 100.667; rounding it first would crop from 152.
        let scene = one_output(vec![floating(7, 1, (151.0 / 1.5, 60.0), (300, 200))]);
        let plan = capture_plan_in(&scene, 7, None).unwrap();
        assert_eq!((plan.pixels.x, plan.pixels.width), (151, 450));
        let placed = placement(&scene, 7).unwrap();
        assert!(!placed.covers(100, 100), "x=100 is left of 100.667");
        assert!(placed.covers(101, 100));
    }

    #[test]
    fn capture_refuses_an_output_change_niri_sends_no_event_for() {
        let window = || floating(7, 1, (100.0, 60.0), (300, 200));
        let mut calls = 0;
        let error = capture_window_in(
            |_| {
                calls += 1;
                // The scale changes during the capture; the layout does not.
                let scale = if calls <= 2 { 1.5 } else { 1.0 };
                Ok(scene(
                    vec![window()],
                    vec![workspace(1, "winit", true, None)],
                    vec![output("winit", 0, 0, (1280, 720), scale, "Normal")],
                    false,
                ))
            },
            7,
            None,
            |_| display("winit", (1280, 720)),
        )
        .unwrap_err();
        assert_eq!(
            error,
            "the niri window or its output changed during capture"
        );
    }

    #[test]
    fn capture_refuses_a_transform_change_that_keeps_every_size() {
        // one_output's winit output is Flipped180 (6); Normal (0) keeps the
        // name, area, scale and image size.
        let one = |_| Ok(one_output(vec![floating(7, 1, (100.0, 60.0), (300, 200))]));
        assert_eq!(
            capture_window_in(one, 7, None, |_| oriented("winit", 0, (1280, 720))).unwrap_err(),
            "the capture was oriented for output transform 0, but the window's output has 6"
        );
        let mut calls = 0;
        let error = capture_window_in(
            |_| {
                calls += 1;
                let transform = if calls <= 2 { "Flipped180" } else { "Normal" };
                Ok(scene(
                    vec![floating(7, 1, (100.0, 60.0), (300, 200))],
                    vec![workspace(1, "winit", true, None)],
                    vec![output("winit", 0, 0, (1280, 720), 1.5, transform)],
                    false,
                ))
            },
            7,
            None,
            |_| display("winit", (1280, 720)),
        )
        .unwrap_err();
        assert_eq!(
            error,
            "the niri window or its output changed during capture"
        );
    }

    #[test]
    fn capture_waits_for_a_settled_window_and_refuses_one_that_keeps_moving() {
        let at = |x: f64| Ok(one_output(vec![floating(7, 1, (x, 60.0), (300, 200))]));
        let mut calls = 0;
        let settling = capture_window_in(
            |_| {
                calls += 1;
                at(if calls == 1 { 90.0 } else { 100.0 })
            },
            7,
            None,
            |_| display("winit", (1280, 720)),
        );
        assert_eq!(settling.unwrap().1.area.width, 853);
        let mut x = 0.0;
        let moving = capture_window_in(
            |_| {
                x += 10.0;
                at(x)
            },
            7,
            None,
            |_| display("winit", (1280, 720)),
        );
        assert_eq!(
            moving.unwrap_err(),
            "the niri window or its output is still changing"
        );
    }

    #[test]
    fn capture_refuses_another_output_or_size() {
        let one = |_| Ok(one_output(vec![floating(7, 1, (100.0, 60.0), (300, 200))]));
        assert_eq!(
            capture_window_in(one, 7, None, |_| display("DP-1", (1280, 720))).unwrap_err(),
            "the display capture copied output \"DP-1\", not the window's output \"winit\""
        );
        assert_eq!(
            capture_window_in(one, 7, None, |_| display("winit", (1920, 1080))).unwrap_err(),
            "the capture is 1920x1080 pixels, but niri reports 1280x720 for output \"winit\""
        );
        assert!(capture_window_in(one, 7, None, |_| display("winit", (1280, 720))).is_ok());
    }

    #[test]
    fn crop_uses_the_window_output_and_refuses_overlap_and_other_pids() {
        let two_outputs = scene(
            vec![floating(7, 2, (100.0, 60.0), (300, 200))],
            vec![
                workspace(1, "DP-1", true, None),
                workspace(2, "DP-2", true, None),
            ],
            vec![
                output("DP-1", 0, 0, (1920, 1080), 1.0, "Normal"),
                output("DP-2", 1920, 0, (1920, 1080), 1.0, "Normal"),
            ],
            false,
        );
        let plan = capture_plan_in(&two_outputs, 7, None).unwrap();
        assert_eq!(plan.output, "DP-2");
        assert_eq!(
            plan.pixels,
            Rect {
                x: 100,
                y: 60,
                width: 300,
                height: 200
            }
        );
        let overlapped = one_output(vec![
            floating(7, 1, (100.0, 60.0), (300, 200)),
            floating(8, 1, (390.0, 250.0), (100, 100)),
        ]);
        assert_eq!(
            capture_plan_in(&overlapped, 7, None),
            Err("another floating window overlaps it, and niri reports no stacking order")
        );
        let window = one_output(vec![floating(7, 1, (100.0, 60.0), (300, 200))]);
        assert_eq!(
            capture_plan_in(&window, 7, Some(1)),
            Err("niri reports the window belongs to a different process")
        );
        let past_edge = one_output(vec![floating(7, 1, (700.0, 60.0), (300, 200))]);
        assert_eq!(
            capture_plan_in(&past_edge, 7, None),
            Err("the window extends past its output's edge")
        );
    }

    #[test]
    fn niri_capture_undoes_flipped_output_transforms() {
        // Native frame: red above blue, as a nested niri's Flipped180 winit
        // output delivers an upright window with red at its top.
        let mut img = image::RgbaImage::new(2, 2);
        let (red, blue) = (image::Rgba([255, 0, 0, 255]), image::Rgba([0, 0, 255, 255]));
        img.put_pixel(0, 0, red);
        img.put_pixel(1, 1, blue);
        let flip = |transform| orient(img.clone(), transform);
        let flipped180 = flip(6).unwrap();
        assert_eq!(
            (*flipped180.get_pixel(0, 1), *flipped180.get_pixel(1, 0)),
            (red, blue)
        );
        let flipped = flip(4).unwrap();
        assert_eq!(
            (*flipped.get_pixel(1, 0), *flipped.get_pixel(0, 1)),
            (red, blue)
        );
        assert_eq!(flip(0).unwrap(), img);
        assert_eq!(
            flip(5).unwrap_err().to_string(),
            "niri output transform 5 is not supported for capture"
        );
    }
}

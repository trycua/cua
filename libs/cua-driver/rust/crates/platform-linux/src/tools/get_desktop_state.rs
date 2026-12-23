// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_contract::DesktopMetadata;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::desktop_state_input,
};
use serde_json::{json, Value};
use std::sync::Arc;

use super::impl_::{
    normalize_desktop_capture_for_action_frame, window_record_json, x11_screen_size, ToolState,
};

// ── get_desktop_state ─────────────────────────────────────────────────────────

pub struct GetDesktopStateTool {
    pub(crate) state: Arc<ToolState>,
}
static GDS_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[async_trait]
impl Tool for GetDesktopStateTool {
    fn def(&self) -> &ToolDef {
        GDS_DEF.get_or_init(|| ToolDef {
            name: "get_desktop_state".into(),
            description: "Capture the full display in the desktop action coordinate frame. \
                Use the returned PNG directly as the coordinate source for actions whose target is \
                {kind:\"desktop\",display_id:\"primary\"}. No AT-SPI walk.".into(),
            input_schema: json!({"type":"object","properties":{
                "session": cua_driver_core::tool_schema::session_schema(),
                "screenshot_out_file":{"type":"string","description":"Write PNG here instead of base64."},
                "metadata_only": cua_driver_core::tool_schema::desktop_metadata_schema(),
                "max_image_dimension": cua_driver_core::tool_schema::desktop_max_image_dimension_schema()
            },"additionalProperties":false}),
            read_only: true, destructive: false, idempotent: false, open_world: false,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let capture_args = args.clone();
        let input = match desktop_state_input(args) {
            Ok(input) => input,
            Err(result) => return result,
        };
        match input.metadata_only {
            Some(DesktopMetadata::Display) => return display_metadata().await,
            Some(DesktopMetadata::Pointer) => return pointer_metadata().await,
            None => {}
        }
        let out_file = input.screenshot_out_file;
        let max_image_dimension = input.max_image_dimension;
        let capture_service = self.state.capture_service.clone();

        let result = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            // Capture the full display at native size first. When the
            // compositor consumes logical input coordinates, normalize the
            // image below so screenshot pixels still land exactly.
            //
            // The agent reads this image, so the Driver's own cursor and
            // session pill are hidden around the grab (or the limitation is
            // reported) instead of being baked over the controls it reads.
            // Hyprland: read the desktop frame once. The screenshot, its action
            // size and the window geometry below all use it.
            let hyprland_plan =
                if crate::wayland::is_wayland() && crate::wayland::hyprland::is_session() {
                    Some(crate::wayland::hyprland::desktop_capture_plan()?)
                } else {
                    None
                };
            // niri: the single output's frame, read before the capture and
            // compared after it.
            let niri_frame = (crate::wayland::is_wayland() && crate::wayland::niri::is_session())
                .then(|| crate::wayland::niri::desktop_snapshot().map(|snapshot| snapshot.frame))
                .transpose()?;
            let umbriel_frame = (crate::wayland::is_wayland()
                && crate::wayland::umbriel_ipc::is_session())
            .then(|| crate::wayland::umbriel_ipc::desktop_snapshot().map(|snapshot| snapshot.frame))
            .transpose()?;
            // KWin and Mutter: the logical frame, read before the capture and
            // compared after it. Their capture is that frame at the largest
            // output scale, or already logical.
            let (logical_layout, kwin_distorted) = match crate::wayland::logical_desktop_layout()? {
                Some(layout) => (Some((layout.compositor, layout.frame)), layout.distorted),
                None => (None, None),
            };
            let logical_frame = logical_layout.as_ref().map(|(_, frame)| frame);
            let ((native_png, coverage), overlay_capture) =
                cursor_overlay::capture_exclusion::capture_excluding_overlays(
                    &crate::overlay_capture::OverlayExcluder,
                    |hidden| {
                        // A multi-monitor layout is composed from the frame
                        // read above, so the image is exactly that frame.
                        let (png, coverage) = match (&hyprland_plan, &niri_frame, &umbriel_frame) {
                            (Some(plan), _, _) if plan.composite => (
                                crate::wayland::hyprland::compose_desktop_capture(&plan.frame)?,
                                crate::capture::DisplayCoverage::Screen,
                            ),
                            (_, Some(frame), _) if frame.outputs.len() > 1 => (
                                crate::wayland::niri::compose_desktop_capture(frame)?,
                                crate::capture::DisplayCoverage::Screen,
                            ),
                            (_, _, Some(frame)) => (
                                crate::wayland::umbriel_ipc::compose_desktop_capture(frame)?,
                                crate::capture::DisplayCoverage::Screen,
                            ),
                            _ => crate::capture::screenshot_display_bytes_with_coverage()?,
                        };
                        let (png, residual) =
                            crate::overlay_capture::verify_hidden_capture(png, hidden);
                        Ok::<_, anyhow::Error>(((png, coverage), residual))
                    },
                )?;
            let (native_w, native_h) = crate::capture::png_dimensions_pub(&native_png)?;
            // True screen size. On a pure-Wayland session (native backend
            // opted in, no X11 DISPLAY) the capture above came from the
            // wlroots `zwlr_screencopy` cascade, whose full-display buffer is
            // the whole output at native (physical) pixels — so the PNG
            // dimensions ARE the true screen size. Querying the X11 root
            // window here would fail with "$DISPLAY variable not set" and
            // abort the tool even though the screenshot already succeeded.
            // Only fall back to the X11 root-window geometry off Wayland, so
            // the X11 / XWayland path is unchanged. See #2017 / Sway testing.
            let hyprland_frame = hyprland_plan.map(|plan| plan.frame);
            let (screen_w, screen_h) = if let Some(frame) = &hyprland_frame {
                (frame.width, frame.height)
            } else if let Some(frame) = logical_frame {
                (frame.width, frame.height)
            } else if let Some(frame) = &niri_frame {
                (frame.width, frame.height)
            } else if let Some(frame) = &umbriel_frame {
                (frame.width, frame.height)
            } else if crate::wayland::is_wayland() {
                crate::capture_action_frame::desktop_action_dimensions((native_w, native_h))?
            } else {
                x11_screen_size()?
            };
            let (png, shot_w, shot_h, scale_factor) =
                normalize_desktop_capture_for_action_frame(native_png, screen_w, screen_h)?;
            // Keep this scale consistent with the display metadata.
            let scale_factor = logical_frame.map_or(scale_factor, |frame| frame.scale);
            // Opt-in long-edge cap: the full-size capture is the desktop
            // action frame; a capped image is mapped back at dispatch
            // (cua_driver_core::desktop_capture_scale) and by its capture_id.
            let (png, shot_w, shot_h) = match max_image_dimension.filter(|cap| *cap > 0) {
                Some(cap) if shot_w.max(shot_h) > cap => {
                    let png = crate::capture::resize_png_if_needed(&png, cap)?;
                    let (w, h) = crate::capture::png_dimensions_pub(&png)?;
                    (png, w, h)
                }
                _ => (png, shot_w, shot_h),
            };
            // Optional: write PNG to disk instead of returning base64.
            let written = if let Some(path) = out_file.as_deref() {
                std::fs::write(path, &png)?;
                Some(path.to_string())
            } else {
                None
            };
            use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
            let b64 = if written.is_some() {
                None
            } else {
                Some(B64.encode(&png))
            };
            // Which pid owns which window is what the agent needs before its
            // first click; without it the first action guesses `pid: 1`.
            let mut windows = crate::wayland::list_windows_dispatch(None);
            windows
                .retain(|w| w.is_on_screen && w.pid.is_some_and(crate::proc_fs::is_process_live));
            if let Some(frame) = &hyprland_frame {
                // Window geometry is in layout coordinates; screenshot pixel
                // (0, 0) is the frame origin. Refuse rather than pair this
                // capture with a layout that changed meanwhile.
                anyhow::ensure!(
                    crate::wayland::hyprland::desktop_frame()? == *frame,
                    "the Hyprland monitor layout changed during get_desktop_state; call it again"
                );
                frame.rebase_windows(&mut windows);
            } else if let Some(frame) = &niri_frame {
                // niri window geometry is in layout coordinates; screenshot
                // pixel (0, 0) is the single output's logical origin.
                anyhow::ensure!(
                    crate::wayland::niri::desktop_snapshot()?.frame == *frame,
                    "the niri output layout changed during get_desktop_state; call it again"
                );
                frame.rebase_windows(&mut windows);
            } else if let Some(frame) = &umbriel_frame {
                anyhow::ensure!(
                    crate::wayland::umbriel_ipc::desktop_snapshot()?.frame == *frame,
                    "the Umbriel output layout changed during get_desktop_state; call it again"
                );
                frame.rebase_windows(&mut windows);
            } else if let Some((compositor, frame)) = &logical_layout {
                // KWin and Mutter window geometry is in layout coordinates too.
                anyhow::ensure!(
                    crate::wayland::logical_desktop_layout()?
                        .map(|layout| layout.frame)
                        .as_ref()
                        == Some(frame),
                    "the {} output layout changed during get_desktop_state; call it again",
                    compositor.name()
                );
                frame.rebase_windows(&mut windows);
            }
            let capture_id = crate::capture_action_frame::publish_desktop(
                &capture_service,
                &capture_args,
                &png,
                (shot_w, shot_h),
                (screen_w, screen_h),
            )?;
            Ok((
                b64,
                shot_w,
                shot_h,
                screen_w,
                screen_h,
                scale_factor,
                written,
                windows,
                capture_id,
                overlay_capture,
                kwin_distorted,
                coverage,
            ))
        })
        .await;

        match result {
            Ok(Ok((
                b64_opt,
                shot_w,
                shot_h,
                screen_w,
                screen_h,
                scale_factor,
                written,
                windows,
                capture_id,
                overlay_capture,
                kwin_distorted,
                coverage,
            ))) => {
                let frame_scale = if shot_w > 0 {
                    f64::from(screen_w) / f64::from(shot_w)
                } else {
                    1.0
                };
                let mut content = Vec::new();
                let mut structured = json!({
                    "platform": "linux",
                    "display": "primary",
                    "screenshot_width": shot_w,
                    "screenshot_height": shot_h,
                    "screen_width": screen_w,
                    "screen_height": screen_h,
                    "scale_factor": scale_factor,
                    "frame_scale": frame_scale,
                    "screenshot_mime_type": "image/png",
                    "windows": windows.iter().map(window_record_json).collect::<Vec<_>>(),
                    "capture_id": capture_id,
                    "agent_overlay_capture": overlay_capture,
                });
                if (frame_scale - 1.0).abs() > 0.001 {
                    // Capped: the uncapped capture is the action frame.
                    structured["screenshot_original_width"] = json!(screen_w);
                    structured["screenshot_original_height"] = json!(screen_h);
                }
                if let Some(b64) = b64_opt {
                    content.push(cua_driver_core::protocol::Content::image_png(b64));
                }
                let window_lines = desktop_window_lines(&windows, frame_scale);
                let mut frame_note = if (frame_scale - 1.0).abs() > 0.001 {
                    format!(
                        "; x/y for scope:\"desktop\" actions are pixels of THIS screenshot \
                         (mapped ×{frame_scale:.2} back to the screen automatically)"
                    )
                } else {
                    String::new()
                };
                cursor_overlay::capture_exclusion::append_summary_note(
                    &mut frame_note,
                    &overlay_capture,
                );
                if let Some(distorted) = kwin_distorted {
                    frame_note.push_str(&format!(
                        "; KWin {} captures rotated output {} distorted: this screenshot does \
                         not match the screen there, and desktop input there is refused",
                        distorted.kwin_version,
                        distorted.outputs.join(", ")
                    ));
                    structured["distorted_outputs"] = json!(distorted.outputs);
                }
                report_coverage(coverage, &mut frame_note, &mut structured);
                if let Some(path) = written {
                    structured["screenshot_file_path"] = json!(path);
                    content.push(cua_driver_core::protocol::Content::text(format!(
                        "✅ Desktop screenshot {shot_w}x{shot_h} written to {path} (screen {screen_w}x{screen_h}{frame_note}){window_lines}"
                    )));
                } else {
                    content.push(cua_driver_core::protocol::Content::text(format!(
                        "✅ Desktop screenshot {shot_w}x{shot_h} (screen {screen_w}x{screen_h}{frame_note}){window_lines}"
                    )));
                }
                ToolResult {
                    content,
                    is_error: None,
                    structured_content: Some(structured),
                    action_record: None,
                }
            }
            Ok(Err(e)) => ToolResult::error(format!("Capture error: {e}")),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
}

/// Name a partial desktop capture in the summary and the structured result.
fn report_coverage(
    coverage: crate::capture::DisplayCoverage,
    frame_note: &mut String,
    structured: &mut Value,
) {
    if coverage == crate::capture::DisplayCoverage::Screen {
        return;
    }
    frame_note.push_str("; this frame has ");
    frame_note.push_str(crate::capture_action_frame::X11_WINDOWS_ONLY_NOTE);
    structured["capture_coverage"] = json!(coverage.wire_name());
}

/// Text block naming every visible window with the `pid` / `window_id` pair
/// that every other tool takes, so the model's first action targets a real
/// process instead of guessing.
fn desktop_window_lines(windows: &[crate::x11::WindowInfo], frame_scale: f64) -> String {
    let px = |v: i32| (f64::from(v) / frame_scale).round() as i32;
    let sz = |v: u32| (f64::from(v) / frame_scale).round() as u32;
    if windows.is_empty() {
        return "\nVisible windows: none (use list_windows / launch_app).".to_owned();
    }
    let mut out =
        String::from("\nVisible windows (use these pid + window_id values in every tool call):");
    for w in windows {
        let title = if w.title.is_empty() {
            "(no title)".to_owned()
        } else {
            format!("\"{}\"", w.title)
        };
        out.push_str(&format!(
            "\n- pid={} window_id={} {} {}x{} at ({},{}){}",
            w.pid.map(|p| p.to_string()).unwrap_or_else(|| "?".into()),
            w.xid,
            title,
            sz(w.width),
            sz(w.height),
            px(w.x),
            px(w.y),
            if w.app_name.is_empty() {
                String::new()
            } else {
                format!(" app={}", w.app_name)
            }
        ));
    }
    out.push_str("\n→ get_window_state(pid, window_id) lists clickable elements; click/type_text take the same pid (+ window_id for x,y).");
    out
}

async fn display_metadata() -> ToolResult {
    let result = tokio::task::spawn_blocking(|| {
        if crate::wayland::is_wayland() {
            // Use one attested snapshot for size, layout origin and
            // powered outputs, even when there is no X11 DISPLAY.
            let layout = if crate::wayland::hyprland::is_session() {
                Some(crate::wayland::hyprland::screen_report()?)
            } else if crate::wayland::niri::is_session() {
                Some(crate::wayland::niri::screen_report()?)
            } else if crate::wayland::umbriel_ipc::is_session() {
                Some(crate::wayland::umbriel_ipc::screen_report()?)
            } else {
                crate::wayland::logical_layout::screen_report()?
            };
            if let Some((frame, monitors)) = layout {
                return Ok((
                    frame.width,
                    frame.height,
                    frame.scale,
                    Some((frame.x, frame.y, monitors)),
                ));
            }
        }
        // X11 reports pixel dimensions; scale factor on X11 is not
        // well-defined per-monitor, so report 1.0 (matches DPI-unaware
        // assumption). Other Wayland compositors retain their existing
        // limitation; do not infer native metadata support there.
        let (w, h) = x11_screen_size()?;
        Ok::<_, anyhow::Error>((w, h, 1.0, None))
    })
    .await;
    match result {
        Ok(Ok((w, h, scale, Some((x, y, monitors))))) => {
            // Tell the agent which monitors are actually on: the desktop
            // frame covers powered monitors only and changes as they turn
            // on or off, so re-read it after any display change.
            let describe = |m: &Value| {
                let name = m["name"].as_str().unwrap_or("?");
                match (
                    m["powered"].as_bool(),
                    m["frame_x"].as_i64(),
                    m["frame_y"].as_i64(),
                ) {
                    (Some(true), Some(x), Some(y)) => format!(
                        "{name} {}x{} on, at ({x},{y}) in the desktop frame",
                        m["width"], m["height"]
                    ),
                    _ => format!("{name} off (standby), not in the desktop frame"),
                }
            };
            let lines: Vec<String> = monitors
                .as_array()
                .into_iter()
                .flatten()
                .map(describe)
                .collect();
            ToolResult::text(format!(
                    "✅ Desktop frame: {w}x{h} points @ {scale}x, spanning every monitor that is on.\n{}",
                    lines.join("\n")
                ))
                .with_structured(json!({
                    "width": w, "height": h, "scale_factor": scale, "monitors": monitors,
                    // Window bounds use compositor layout coordinates. Frame
                    // pixel (0, 0) can be on an output left of or above (0, 0).
                    "frame_origin": {"x":x, "y":y},
                }))
        }
        // Matches Swift text format 1:1.
        Ok(Ok((w, h, scale, None))) => {
            ToolResult::text(format!("✅ Main display: {w}x{h} points @ {scale}x"))
                .with_structured(json!({ "width": w, "height": h, "scale_factor": scale }))
        }
        Ok(Err(e)) => ToolResult::error(e.to_string()),
        Err(e) => ToolResult::error(format!("Task error: {e}")),
    }
}

async fn pointer_metadata() -> ToolResult {
    use crate::routes::{CursorReadout, LinuxCursorReadout as _};
    let result = tokio::task::spawn_blocking(|| crate::routes::routes().cursor_position()).await;
    match result {
            Ok(Ok(CursorReadout::Compositor(x, y))) => {
                ToolResult::text(format!("✅ Cursor at ({x}, {y}) in the desktop frame"))
                    .with_structured(json!({ "x": x, "y": y, "source": "compositor" }))
            }
            Ok(Ok(CursorReadout::Unsupported {
                last_synthetic: Some((x, y)),
            })) => ToolResult::text(format!(
                "✅ Cursor at ({x}, {y}) (synthetic — last pointer move in this process)"
            ))
            .with_structured(json!({
                "x": x, "y": y, "source": "synthetic"
            })),
            Ok(Ok(CursorReadout::Unsupported {
                last_synthetic: None,
            })) => ToolResult::text(
                "Cursor position unknown on Wayland — no pointer move has been issued in this process yet.".to_string()
            ).with_structured(json!({ "source": "synthetic", "available": false })),
            Ok(Ok(CursorReadout::X11(x, y))) => ToolResult::text(format!("✅ Cursor at ({x}, {y})"))
                .with_structured(json!({ "x": x, "y": y, "source": "x11" })),
            Ok(Err(e)) => ToolResult::error(e.to_string()),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
}

#[cfg(test)]
mod background_budget_tests {
    use super::*;

    #[test]
    fn desktop_window_lines_expose_pid_and_window_id() {
        let windows = vec![crate::x11::WindowInfo {
            xid: 0x2e00003,
            pid: Some(4321),
            app_name: "libreoffice".into(),
            title: "Untitled 1 - LibreOffice Calc".into(),
            is_on_screen: true,
            z_index: None,
            x: 0,
            y: 27,
            width: 1920,
            height: 1053,
        }];
        let text = desktop_window_lines(&windows, 1.0);
        assert!(text.contains("pid=4321 window_id=48234499"));
        assert!(text.contains("LibreOffice Calc"));
        assert!(text.contains("app=libreoffice"));
        assert!(text.contains("get_window_state(pid, window_id)"));
        assert!(desktop_window_lines(&[], 1.0).contains("none"));
        // A downsized desktop screenshot reports window rects in ITS pixels.
        let scaled = desktop_window_lines(&windows, 1.5);
        assert!(scaled.contains("1280x702 at (0,18)"), "{scaled}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::DisplayCoverage;

    #[test]
    fn only_a_frame_of_x11_windows_is_reported_as_partial() {
        let mut note = String::new();
        let mut structured = json!({});
        report_coverage(DisplayCoverage::Screen, &mut note, &mut structured);
        assert_eq!(note, "");
        assert_eq!(structured, json!({}));

        report_coverage(DisplayCoverage::X11WindowsOnly, &mut note, &mut structured);
        assert!(
            note.starts_with("; this frame has X11 windows only")
                && note.contains("native Wayland windows are missing"),
            "{note}"
        );
        assert_eq!(structured["capture_coverage"], "x11_windows_only");
    }
}

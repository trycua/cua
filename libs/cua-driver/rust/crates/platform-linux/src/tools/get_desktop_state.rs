// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::routes::LinuxCapture as _;
use async_trait::async_trait;
use cua_driver_contract::GetDesktopStateInput;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_typed_input,
};
use serde_json::{json, Value};
use std::sync::Arc;

use super::impl_::{normalize_desktop_capture_for_action_frame, window_record_json, ToolState};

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
            description: "Capture the desktop action frame. Use the delivered PNG with scope:\"desktop\" and its one-shot \
                capture_id. Check capture_provenance, capture_coverage and inventory before targeting. A partial \
                image or XWayland list can omit native windows. A layout change invalidates the capture, even \
                when the dimensions stay the same. No AT-SPI walk.".into(),
            input_schema: json!({"type":"object","properties":{
                "session": cua_driver_core::tool_schema::session_schema(),
                "screenshot_out_file":{"type":"string","description":"Write PNG here instead of base64."},
                "max_image_dimension": cua_driver_core::tool_schema::desktop_max_image_dimension_schema()
            },"additionalProperties":false}),
            read_only: true, destructive: false, idempotent: false, open_world: false,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let capture_args = args.clone();
        let input = match parse_typed_input::<GetDesktopStateInput>("get_desktop_state", args) {
            Ok(input) => input,
            Err(result) => return result,
        };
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
            let layout = crate::layout::LayoutSnapshot::current()?;
            let frame = &layout.frame;
            let (captured, overlay_capture) =
                cursor_overlay::capture_exclusion::capture_excluding_overlays(
                    &crate::overlay_capture::OverlayExcluder,
                    |hidden| {
                        let mut captured =
                            crate::routes::routes().capture_display(Some(&layout))?;
                        let (png, residual) =
                            crate::overlay_capture::verify_hidden_capture(captured.png, hidden);
                        captured.png = png;
                        Ok::<_, anyhow::Error>((captured, residual))
                    },
                )?;
            let provenance = captured.evidence(&overlay_capture);
            let coverage = captured.coverage;
            let native_png = captured.png;
            let (screen_w, screen_h) = (frame.width, frame.height);
            let (png, shot_w, shot_h, _) =
                normalize_desktop_capture_for_action_frame(native_png, screen_w, screen_h)?;
            let scale_factor = frame.scale;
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
            let listing = crate::inventory::list(None)?;
            let inventory = listing.status();
            let (mut windows, geometry) = listing.into_report();
            windows
                .retain(|w| w.is_on_screen && w.pid.is_some_and(crate::proc_fs::is_process_live));
            layout.verify()?;
            frame.rebase_windows(&mut windows);
            let kwin_distorted = layout.distorted.clone();
            let capture_id = crate::capture_action_frame::publish_desktop(
                &capture_service,
                &capture_args,
                &png,
                (shot_w, shot_h),
                layout.native_dimensions()?,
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
                geometry,
                inventory,
                capture_id,
                overlay_capture,
                provenance,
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
                geometry,
                inventory,
                capture_id,
                overlay_capture,
                provenance,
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
                    "inventory":inventory,"windows": windows.iter().map(|w|geometry.describe(w,window_record_json(w))).collect::<Vec<_>>(),
                    "capture_id": capture_id,
                    "agent_overlay_capture": overlay_capture,"capture_provenance": provenance,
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

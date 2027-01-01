// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The answer of `get_desktop_state`.

use crate::{
    engine::observe::{response, DesktopObservation},
    os::DesktopDetail,
    protocol::{Content, ToolResult},
    window_state_view::append_capture_id,
    wire,
};

use serde_json::json;

/// The image as it was delivered, in `shown` or in `file`.
pub(crate) fn desktop_image(observation: DesktopObservation) -> ToolResult {
    let DesktopObservation {
        platform,
        image,
        shown,
        file,
        capture_id,
        display_only: observation_only,
    } = observation;
    let (w, h) = image.size;
    let (sw, sh) = image.screen;
    let frame_scale = image.region.map_or(f64::from(sw), |r| r.width) / f64::from(w.max(1));
    let mut data = json!({
        "platform": platform,
        "display": image.display_id,
        "frame_origin": {"x":image.origin.0,"y":image.origin.1},
        "screenshot_width": w,
        "screenshot_height": h,
        "screen_width": sw,
        "screen_height": sh,
        "scale_factor": image.scale,
        "frame_scale": frame_scale,
        "screenshot_mime_type": image.encoding.mime_type(),
        "agent_overlay_capture": image.overlay,
    });
    if let Some(region) = image.region {
        data["screenshot_region"] = json!(region);
        if !observation_only {
            crate::element_frame::publish_coordinate_space(&mut data, w, h);
        }
    }
    if observation_only {
        data["display_only"] = json!(true);
        data["frame_note"]=json!("Display-only preview; not registered for input actions. Obtain a normal get_desktop_state screenshot before acting.");
    }
    if image.original != image.size {
        data["screenshot_original_width"] = json!(image.original.0);
        data["screenshot_original_height"] = json!(image.original.1);
    }
    let mut summary = format!("Desktop screenshot {w}x{h}");
    if let Some(path) = &file {
        data["screenshot_file_path"] = json!(path);
        summary.push_str(&format!(" written to {path}"));
    }
    summary.push_str(&format!(" (screen {sw}x{sh}"));
    if !observation_only && (frame_scale - 1.0).abs() > 0.001 {
        summary.push_str("; x and y of a desktop action are pixels of this screenshot");
    }
    wire::append_overlay_note(&mut summary, &image.overlay);
    let mut listed = String::new();
    if let DesktopDetail::Session {
        windows,
        distorted,
        legacy_windows_only,
    } = &image.detail
    {
        data["windows"] = wire::window_records(windows);
        listed = wire::desktop_windows(
            windows,
            image
                .region
                .unwrap_or_else(|| crate::region::Region::full(image.screen)),
            image.size,
        );
        if let Some(distorted) = distorted {
            data["distorted_outputs"] = json!(distorted.outputs);
            summary.push_str(&format!(
                "; {} captures rotated output {} distorted, and desktop input there is refused",
                distorted.by,
                distorted.outputs.join(", ")
            ));
        }
        if *legacy_windows_only {
            data["capture_coverage"] = json!("x11_windows_only");
            summary.push_str(&format!("; this frame has {}", wire::X11_WINDOWS_ONLY));
        }
    }
    summary.push(')');
    summary.push_str(&listed);
    if let Some(id) = &capture_id {
        data["capture_id"] = json!(id);
        append_capture_id(&mut summary, id);
    }
    let mut content: Vec<_> = shown.into_iter().collect();
    content.push(Content::text(summary));
    response(content, data)
}

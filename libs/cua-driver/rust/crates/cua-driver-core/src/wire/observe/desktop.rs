// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The answer of `get_desktop_state`.

use crate::{
    engine::observe::{response, DesktopImage},
    os_backend::DesktopDetail,
    protocol::{Content, ToolResult},
    window_state_view::append_capture_id,
    wire,
};
use cua_driver_contract::Platform;
use serde_json::json;

pub(crate) fn desktop_failed(platform: Platform, error: &dyn std::fmt::Display) -> String {
    match platform {
        Platform::Linux => format!("Capture error: {error}"),
        _ => format!("Desktop screenshot failed: {error}"),
    }
}

/// The image as it was delivered, in `shown` or in `file`.
pub(crate) fn desktop_image(
    platform: Platform,
    image: &DesktopImage,
    shown: Option<Content>,
    file: Option<String>,
    capture_id: Option<String>,
    observation_only: bool,
) -> ToolResult {
    let (w, h) = image.size;
    let (sw, sh) = image.screen;
    let frame_scale = f64::from(sw) / f64::from(w.max(1));
    let mut data = json!({
        "platform": platform,
        "display": "primary",
        "screenshot_width": w,
        "screenshot_height": h,
        "screen_width": sw,
        "screen_height": sh,
        "scale_factor": image.scale,
        "screenshot_mime_type": image.encoding.mime_type(),
        "agent_overlay_capture": image.overlay,
    });
    if image.original != image.size {
        data["screenshot_original_width"] = json!(image.original.0);
        data["screenshot_original_height"] = json!(image.original.1);
    }
    if let Some(path) = &file {
        data["screenshot_file_path"] = json!(path);
    }
    if let Some(id) = &capture_id {
        data["capture_id"] = json!(id);
    }
    let mut note = String::new();
    let mut listed = String::new();
    wire::append_overlay_note(&mut note, &image.overlay);
    if let DesktopDetail::Session {
        windows,
        distorted,
        x11_windows_only,
    } = &image.detail
    {
        data["windows"] = wire::window_records(windows);
        listed = wire::desktop_windows(windows, frame_scale);
        if let Some(distorted) = distorted {
            note.push_str(&wire::distorted(distorted));
            data["distorted_outputs"] = json!(distorted.outputs);
        }
        if *x11_windows_only {
            note.push_str(&format!("; this frame has {}", wire::X11_WINDOWS_ONLY));
            data["capture_coverage"] = json!("x11_windows_only");
        }
    }
    let mut summary = match platform {
        Platform::Linux => {
            data["frame_scale"] = json!(frame_scale);
            if !observation_only && (frame_scale - 1.0).abs() > 0.001 {
                note.insert_str(
                    0,
                    &format!(
                        "; x/y for scope:\"desktop\" actions are pixels of THIS screenshot \
                         (mapped ×{frame_scale:.2} back to the screen automatically)"
                    ),
                );
            }
            let output = file.map(|p| format!(" written to {p}")).unwrap_or_default();
            format!("✅ Desktop screenshot {w}x{h}{output} (screen {sw}x{sh}{note}){listed}")
        }
        Platform::Macos => format!(
            "desktop screenshot {w}x{h} px (screen {sw}x{sh} pts @ {}x){note}",
            image.scale
        ),
        Platform::Windows => {
            format!("desktop screenshot {w}x{h} px (screen {sw}x{sh} px){note}")
        }
    };
    if let Some(id) = &capture_id {
        append_capture_id(&mut summary, id);
    }
    let mut content: Vec<_> = shown.into_iter().collect();
    content.push(Content::text(summary));
    response(content, data)
}

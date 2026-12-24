// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::os_backend::DesktopImage;
use cua_driver_core::protocol::ToolResult;
use serde_json::json;

use super::impl_::physical_screen_size;
#[cfg(test)]
use super::impl_::ToolState;

#[cfg(test)]
use cua_driver_core::os_backend::is_windowless_desktop_action;

fn scale() -> f64 {
    let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForSystem() };
    if dpi == 0 {
        1.0
    } else {
        f64::from(dpi) / 96.0
    }
}
impl super::backend::Native {
    pub(super) fn capture_desktop(
        &self,
        _session: Option<&str>,
        cap: Option<u32>,
    ) -> Result<DesktopImage, ToolResult> {
        let failed = |error| ToolResult::error(format!("Desktop screenshot failed: {error}"));
        let (sw, sh) = physical_screen_size();
        let (raw, overlay) =
            crate::capture::screenshot_display_image_excluding_overlay().map_err(failed)?;
        let original = raw.dimensions().map_err(failed)?;
        let (png, w, h) = raw
            .encode(
                cap.unwrap_or(0),
                cua_driver_core::image_utils::ScreenshotEncoding::Png,
            )
            .map_err(failed)?;
        Ok(DesktopImage {
            png,
            size: (w, h),
            original,
            screen: (sw as u32, sh as u32),
            scale: scale(),
            overlay,
            extra: json!({}),
            note: String::new(),
            windows: String::new(),
        })
    }
}

pub(super) async fn display_metadata() -> ToolResult {
    // With permonitorv2 DPI awareness (set in cua-driver.manifest),
    // SM_CXSCREEN/SM_CYSCREEN return PHYSICAL pixels — the same
    // coordinate space screenshots and pixel clicks use on Windows.
    // Report these as-is, along with the scale factor for reference.
    let (w, h) = physical_screen_size();
    let scale = scale();
    ToolResult::text(format!("✅ Main display: {w}x{h} pixels @ {scale}x"))
        .with_structured(json!({ "width": w, "height": h, "scale_factor": scale }))
}

pub(super) async fn pointer_metadata() -> ToolResult {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut pt = POINT { x: 0, y: 0 };
    if let Err(error) = unsafe { GetCursorPos(&mut pt) } {
        return ToolResult::error(error.to_string());
    }
    ToolResult::text(format!("✅ Cursor at ({}, {})", pt.x, pt.y))
        .with_structured(json!({ "x": pt.x, "y": pt.y }))
}

#[cfg(test)]
mod desktop_scope_tests {
    use super::is_windowless_desktop_action;
    use cua_driver_core::tool::Tool;
    use serde_json::json;

    // ── is_windowless_desktop_action ──────────────────────────────────────────

    #[test]
    fn windowless_true_for_xy_under_desktop_scope_click_shape() {
        // Click arg shape: {x, y}.
        assert!(is_windowless_desktop_action(
            &json!({"x": 10, "y": 20, "scope": "desktop"})
        ));
    }

    #[test]
    fn windowless_false_when_pid_present() {
        assert!(!is_windowless_desktop_action(&json!({
            "x": 10, "y": 20, "pid": 5, "scope": "desktop"
        })));
    }

    #[test]
    fn windowless_false_when_window_id_present() {
        assert!(!is_windowless_desktop_action(&json!({
            "x": 10, "y": 20, "window_id": 99, "scope": "desktop"
        })));
    }

    #[test]
    fn windowless_false_under_window_scope() {
        assert!(!is_windowless_desktop_action(&json!({
            "x": 10, "y": 20, "scope": "window"
        })));
    }

    #[test]
    fn windowless_false_when_xy_missing() {
        assert!(!is_windowless_desktop_action(
            &json!({"x": 10, "scope": "desktop"})
        ));
        assert!(!is_windowless_desktop_action(
            &json!({"y": 20, "scope": "desktop"})
        ));
        assert!(!is_windowless_desktop_action(&json!({"scope": "desktop"})));
        // Non-numeric x/y must not qualify.
        assert!(!is_windowless_desktop_action(&json!({
            "x": "10", "y": "20", "scope": "desktop"
        })));
    }

    // ── get_desktop_state schema ──────────────────────────────────────────────

    #[test]
    fn get_desktop_state_schema_rejects_window_scoped_fields() {
        let tool =
            super::ToolState::new(None).tool(cua_driver_core::os_backend::Operation::Desktop);
        // The portable get_desktop_state contract pins the accepted fields and
        // annotations; it cannot see a window-scoped field added to live.
        let d = tool.def();
        let props = d.input_schema["properties"].as_object().unwrap();
        assert!(!props.contains_key("pid"), "must not accept pid");
        assert!(
            !props.contains_key("window_id"),
            "must not accept window_id"
        );
        assert_eq!(d.input_schema["additionalProperties"], json!(false));
    }
}

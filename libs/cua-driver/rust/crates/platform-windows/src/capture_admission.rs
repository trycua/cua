// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use std::sync::Arc;

use cua_driver_core::capture_runtime::{
    CaptureActionRequest, CaptureService, CaptureTarget, NativeActionDimensions,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WindowsCaptureTarget {
    Window { pid: u32, window_id: u64 },
    PrimaryDesktop,
}

impl WindowsCaptureTarget {
    fn core(self) -> CaptureTarget {
        match self {
            Self::Window { pid, window_id } => CaptureTarget::Window { pid, window_id },
            Self::PrimaryDesktop => CaptureTarget::PrimaryDesktop,
        }
    }
}

pub(crate) fn round_action_point(x: f64, y: f64) -> anyhow::Result<(i32, i32)> {
    fn round(value: f64) -> anyhow::Result<i32> {
        let rounded = value.round();
        anyhow::ensure!(
            rounded.is_finite() && rounded >= f64::from(i32::MIN) && rounded <= f64::from(i32::MAX),
            "capture action coordinate is outside the Windows pixel range"
        );
        Ok(rounded as i32)
    }
    Ok((round(x)?, round(y)?))
}

pub(crate) struct WindowsCaptureBridge {
    service: Arc<CaptureService>,
}

impl WindowsCaptureBridge {
    pub(crate) fn new(service: Arc<CaptureService>) -> Arc<Self> {
        Arc::new(Self { service })
    }

    pub(crate) fn service(&self) -> &CaptureService {
        &self.service
    }

    pub(crate) fn admit_click(
        &self,
        call: &cua_driver_core::command::Call,
        target: WindowsCaptureTarget,
        screenshot_x: f64,
        screenshot_y: f64,
    ) -> anyhow::Result<Option<(f64, f64)>> {
        if call.capture_id.is_none() {
            return Ok(None);
        }
        let current = live_size(target)?;
        self.admit_click_with_size(call, target, current, screenshot_x, screenshot_y)
    }

    fn admit_click_with_size(
        &self,
        call: &cua_driver_core::command::Call,
        target: WindowsCaptureTarget,
        (width, height): (u32, u32),
        screenshot_x: f64,
        screenshot_y: f64,
    ) -> anyhow::Result<Option<(f64, f64)>> {
        let Some(capture_id) = &call.capture_id else {
            return Ok(None);
        };
        let binding = self.service.session_binding(call.session())?;
        let admission = self.service.admit_action(CaptureActionRequest {
            capture_id: capture_id.parse()?,
            binding,
            target: target.core(),
            current_native_action_dimensions: NativeActionDimensions::new(width, height)?,
            screenshot_x,
            screenshot_y,
        })?;
        Ok(Some((admission.action_x, admission.action_y)))
    }
}

/// The size of the target in capture pixels now.
#[cfg(target_os = "windows")]
fn live_size(target: WindowsCaptureTarget) -> anyhow::Result<(u32, u32)> {
    let png = match target {
        WindowsCaptureTarget::Window { pid, window_id } => {
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindow};
            let hwnd = HWND(window_id as usize as *mut std::ffi::c_void);
            anyhow::ensure!(
                unsafe { IsWindow(Some(hwnd)).as_bool() },
                "native window was replaced"
            );
            let mut owner_pid = 0_u32;
            unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner_pid)) };
            anyhow::ensure!(
                owner_pid == pid,
                "native window owner changed after capture"
            );
            crate::capture::screenshot_window_bytes(window_id)?
        }
        WindowsCaptureTarget::PrimaryDesktop => crate::capture::screenshot_display_bytes()?,
    };
    crate::capture::png_dimensions_pub(&png)
}

#[cfg(not(target_os = "windows"))]
fn live_size(_target: WindowsCaptureTarget) -> anyhow::Result<(u32, u32)> {
    anyhow::bail!("live Windows capture validation is unavailable on this platform")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use cua_driver_core::capture_runtime::{admission_error_code, CaptureService};
    use cua_driver_core::command::Call;
    use serde_json::json;

    use super::{round_action_point, WindowsCaptureBridge, WindowsCaptureTarget};

    fn png() -> Vec<u8> {
        cua_driver_core::image_utils::encode_rgba_to_png(&[10, 20, 30, 255], 1, 1).unwrap()
    }

    fn call(capture_id: Option<String>) -> Call {
        let mut call = Call::parse(&json!({"session": "capture-test"}));
        call.capture_id = capture_id;
        call
    }

    fn publish(bridge: &WindowsCaptureBridge, target: WindowsCaptureTarget) -> String {
        let call = call(None);
        let (service, session) = (bridge.service(), call.session());
        let id = service.register(session, target.core(), png(), (1, 1), (1, 1));
        id.unwrap()
    }

    #[test]
    fn admitted_centers_round_once_at_native_dispatch_boundary() {
        assert_eq!(round_action_point(10.49, -20.49).unwrap(), (10, -20));
        assert_eq!(round_action_point(10.5, -20.5).unwrap(), (11, -21));
        assert!(round_action_point(f64::NAN, 0.0).is_err());
        assert!(round_action_point(f64::from(i32::MAX) + 1.0, 0.0).is_err());
    }

    #[test]
    fn target_mismatch_refuses_before_dispatch() {
        let bridge = WindowsCaptureBridge::new(Arc::new(CaptureService::default()));
        let capture_id = publish(
            &bridge,
            WindowsCaptureTarget::Window {
                pid: 7,
                window_id: 70,
            },
        );
        let request = call(Some(capture_id));
        let admission = bridge.admit_click_with_size(
            &request,
            WindowsCaptureTarget::Window {
                pid: 7,
                window_id: 71,
            },
            (1, 1),
            0.0,
            0.0,
        );
        let mut dispatches = 0;
        if admission.is_ok() {
            dispatches += 1;
        }
        assert_eq!(
            admission_error_code(&admission.unwrap_err()),
            "capture_target_mismatch"
        );
        assert_eq!(dispatches, 0);
    }

    #[test]
    fn out_of_bounds_point_reports_the_shared_coordinate_code() {
        let bridge = WindowsCaptureBridge::new(Arc::new(CaptureService::default()));
        let target = WindowsCaptureTarget::PrimaryDesktop;
        let capture_id = publish(&bridge, target);
        let request = call(Some(capture_id));
        let admission = bridge.admit_click_with_size(&request, target, (1, 1), 5.0, 0.0);
        assert_eq!(
            admission_error_code(&admission.unwrap_err()),
            "capture_coordinate_invalid"
        );
    }

    #[test]
    fn retired_capture_refuses_before_dispatch() {
        let bridge = WindowsCaptureBridge::new(Arc::new(CaptureService::default()));
        let target = WindowsCaptureTarget::PrimaryDesktop;
        let capture_id = publish(&bridge, target);
        bridge.service.retire_session_id("capture-test");
        let request = call(Some(capture_id));
        let admission = bridge.admit_click_with_size(&request, target, (1, 1), 0.0, 0.0);
        let mut dispatches = 0;
        if admission.is_ok() {
            dispatches += 1;
        }
        assert_eq!(
            admission_error_code(&admission.unwrap_err()),
            "capture_not_found"
        );
        assert_eq!(dispatches, 0);
    }

    #[test]
    fn cross_session_capture_refuses_before_dispatch() {
        let bridge = WindowsCaptureBridge::new(Arc::new(CaptureService::default()));
        let target = WindowsCaptureTarget::PrimaryDesktop;
        let capture_id = publish(&bridge, target);
        let request = Call::parse(&json!({
            "capture_id": capture_id,
            "session": "another-session",
        }));
        let admission = bridge.admit_click_with_size(&request, target, (1, 1), 0.0, 0.0);
        assert_eq!(
            admission_error_code(&admission.unwrap_err()),
            "capture_generation_mismatch"
        );
    }

    #[test]
    fn live_resize_refuses_before_dispatch_without_consuming_capture() {
        let bridge = WindowsCaptureBridge::new(Arc::new(CaptureService::default()));
        let target = WindowsCaptureTarget::Window {
            pid: 7,
            window_id: 70,
        };
        let capture_id = publish(&bridge, target);
        let request = call(Some(capture_id));
        let mut dispatches = 0;
        let refusal = bridge.admit_click_with_size(&request, target, (2, 1), 0.25, 0.25);
        if refusal.is_ok() {
            dispatches += 1;
        }
        assert_eq!(dispatches, 0);
        assert_eq!(
            admission_error_code(&refusal.unwrap_err()),
            "capture_frame_mismatch"
        );
        assert_eq!(
            bridge
                .admit_click_with_size(&request, target, (1, 1), 0.25, 0.25,)
                .unwrap(),
            Some((0.25, 0.25))
        );
    }

    #[test]
    fn ordinary_click_without_capture_id_skips_live_capture_validation() {
        let bridge = WindowsCaptureBridge::new(Arc::new(CaptureService::default()));
        let request = call(None);
        assert_eq!(
            bridge
                .admit_click(&request, WindowsCaptureTarget::PrimaryDesktop, 0.25, 0.25,)
                .unwrap(),
            None
        );
    }
}

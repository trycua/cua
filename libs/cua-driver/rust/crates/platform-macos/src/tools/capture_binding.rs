// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Thin macOS adapter over the runtime-owned immutable capture service.
//!
//! The common runtime owns registry and session generations plus atomic action
//! admission. Keep its facade calls here so signature changes stay isolated.

use cua_driver_core::{
    capture_runtime::{
        CaptureActionError, CaptureActionRequest, CaptureIdParseError, CaptureService,
        CaptureTarget, NativeActionDimensions,
    },
    os_backend::Refusal,
};
use std::sync::Arc;

pub(crate) struct MacCaptureBindings {
    service: Arc<CaptureService>,
}

impl MacCaptureBindings {
    pub(super) fn new(service: Arc<CaptureService>) -> Self {
        Self { service }
    }

    pub(super) fn service(&self) -> &CaptureService {
        &self.service
    }

    pub(super) fn admit_window_click(
        &self,
        capture_id: &str,
        call: &cua_driver_core::call::Call,
        pid: i32,
        window_id: u32,
        native: (u32, u32),
        point: (f64, f64),
    ) -> Result<(f64, f64), Refusal> {
        let target = CaptureTarget::Window {
            pid: u32::try_from(pid)
                .map_err(|_| capture_error("invalid_target", "pid is negative"))?,
            window_id: u64::from(window_id),
        };
        let current = NativeActionDimensions::new(native.0, native.1)
            .map_err(|error| capture_error("capture_target_mismatch", error))?;
        self.admit_with_live_dimensions(capture_id, call, target, current, point.0, point.1)
    }

    pub(super) fn admit_desktop_click(
        &self,
        capture_id: &str,
        call: &cua_driver_core::call::Call,
        x: f64,
        y: f64,
    ) -> Result<(f64, f64), Refusal> {
        let (width, height, _) = crate::os::screen::main_screen_size().ok_or_else(|| {
            capture_error("capture_target_mismatch", "primary display is unavailable")
        })?;
        let native = NativeActionDimensions::new(
            u32::try_from(width).map_err(|_| {
                capture_error("capture_target_mismatch", "display width is out of range")
            })?,
            u32::try_from(height).map_err(|_| {
                capture_error("capture_target_mismatch", "display height is out of range")
            })?,
        )
        .map_err(|error| capture_error("capture_target_mismatch", error))?;
        self.admit_with_live_dimensions(
            capture_id,
            call,
            CaptureTarget::PrimaryDesktop,
            native,
            x,
            y,
        )
    }

    fn admit_with_live_dimensions(
        &self,
        capture_id: &str,
        call: &cua_driver_core::call::Call,
        target: CaptureTarget,
        current_native_action_dimensions: NativeActionDimensions,
        x: f64,
        y: f64,
    ) -> Result<(f64, f64), Refusal> {
        let binding = self
            .service
            .session_binding(call.session())
            .map_err(|error| capture_error("capture_binding_failed", error))?;
        let parsed = capture_id
            .parse()
            .map_err(|error: CaptureIdParseError| capture_error(error.wire_code(), error))?;
        self.service
            .admit_action(CaptureActionRequest {
                capture_id: parsed,
                binding,
                target,
                current_native_action_dimensions,
                screenshot_x: x,
                screenshot_y: y,
            })
            .map(|admission| (admission.action_x, admission.action_y))
            .map_err(admission_refusal)
    }

    pub(super) fn retire_session(&self, session_id: &str) {
        self.service.retire_session_id(session_id);
    }

    pub(super) fn retire_runtime(&self) {
        self.service.retire_runtime();
    }
}

fn admission_refusal(error: CaptureActionError) -> Refusal {
    let Some(hint) = error.session_hint() else {
        return capture_error(error.wire_code(), error);
    };
    Refusal::other(
        error.wire_code(),
        format!("capture binding failed: {error}. Not dispatching click. {hint}"),
        serde_json::json!({"effect": "refused", "hint": hint}),
    )
}

fn capture_error_message(error: impl std::fmt::Display) -> String {
    format!("capture binding failed: {error}. Not dispatching click.")
}

fn capture_error(code: &'static str, error: impl std::fmt::Display) -> Refusal {
    Refusal::other(
        code,
        capture_error_message(error),
        serde_json::json!({"effect": "refused"}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(session: &str) -> cua_driver_core::call::Call {
        cua_driver_core::call::Call::parse(&serde_json::json!({ "_session_id": session }))
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(width, height, image::Rgba([1, 2, 3, 255]));
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    fn publish(
        bindings: &MacCaptureBindings,
        call: &cua_driver_core::call::Call,
        target: CaptureTarget,
        encoded: (u32, u32),
        native: (u32, u32),
    ) -> String {
        let png = png(encoded.0, encoded.1);
        let service = bindings.service();
        service
            .register(call.session(), target, png, encoded, native)
            .unwrap()
    }

    fn admit_desktop(
        bindings: &MacCaptureBindings,
        capture_id: &str,
        args: &cua_driver_core::call::Call,
        x: f64,
        y: f64,
        native: (u32, u32),
    ) -> Result<(f64, f64), Refusal> {
        bindings.admit_with_live_dimensions(
            capture_id,
            args,
            CaptureTarget::PrimaryDesktop,
            NativeActionDimensions::new(native.0, native.1).unwrap(),
            x,
            y,
        )
    }

    fn admit_window(
        bindings: &MacCaptureBindings,
        capture_id: &str,
        args: &cua_driver_core::call::Call,
        (pid, window_id): (u32, u64),
        x: f64,
        y: f64,
        native: (u32, u32),
    ) -> Result<(f64, f64), Refusal> {
        bindings.admit_with_live_dimensions(
            capture_id,
            args,
            CaptureTarget::Window { pid, window_id },
            NativeActionDimensions::new(native.0, native.1).unwrap(),
            x,
            y,
        )
    }

    #[test]
    fn mismatch_and_invalid_coordinate_refuse_without_consuming_or_dispatching() {
        let service = Arc::new(CaptureService::default());
        let bindings = MacCaptureBindings::new(service);
        let args = args("click-session");
        let capture_id = publish(
            &bindings,
            &args,
            CaptureTarget::PrimaryDesktop,
            (4, 4),
            (2, 2),
        );
        let mut dispatched = false;
        let mismatch = admit_window(&bindings, &capture_id, &args, (1, 1), 1.0, 1.0, (2, 2));
        if mismatch.is_ok() {
            dispatched = true;
        }
        assert!(!dispatched);
        assert_eq!(
            mismatch.unwrap_err().fields()["code"],
            "capture_target_mismatch"
        );

        let invalid = admit_desktop(&bindings, &capture_id, &args, 5.0, 1.0, (2, 2));
        assert_eq!(
            invalid.unwrap_err().fields()["code"],
            "capture_coordinate_invalid"
        );

        assert_eq!(
            admit_desktop(&bindings, &capture_id, &args, 2.0, 2.0, (2, 2)).unwrap(),
            (1.0, 1.0)
        );
        assert_eq!(
            admit_desktop(&bindings, &capture_id, &args, 2.0, 2.0, (2, 2))
                .unwrap_err()
                .fields()["code"],
            "capture_not_found"
        );
    }

    #[test]
    fn another_session_generation_cannot_admit_the_capture() {
        let service = Arc::new(CaptureService::default());
        let bindings = MacCaptureBindings::new(service);
        let owner = args("owner-session");
        let capture_id = publish(
            &bindings,
            &owner,
            CaptureTarget::PrimaryDesktop,
            (2, 2),
            (2, 2),
        );
        let error = admit_desktop(
            &bindings,
            &capture_id,
            &args("other-session"),
            1.0,
            1.0,
            (2, 2),
        )
        .unwrap_err();
        let structured = error.fields();
        assert_eq!(structured["code"], "capture_generation_mismatch");
        assert_eq!(
            structured["hint"],
            cua_driver_core::capture_runtime::CAPTURE_SESSION_HINT
        );
    }

    #[test]
    fn session_retirement_reports_capture_not_found() {
        let service = Arc::new(CaptureService::default());
        let bindings = MacCaptureBindings::new(service);
        let args = args("retired-session");
        let capture_id = publish(
            &bindings,
            &args,
            CaptureTarget::PrimaryDesktop,
            (2, 2),
            (2, 2),
        );
        bindings.retire_session("retired-session");
        let error = admit_desktop(&bindings, &capture_id, &args, 1.0, 1.0, (2, 2)).unwrap_err();
        let structured = error.fields();
        assert_eq!(structured["code"], "capture_not_found");
        assert_eq!(
            structured["hint"],
            cua_driver_core::capture_runtime::CAPTURE_SESSION_HINT
        );
    }

    #[test]
    fn live_resize_refuses_before_dispatch_and_preserves_capture() {
        let service = Arc::new(CaptureService::default());
        let bindings = MacCaptureBindings::new(service.clone());
        let args = args("resize-session");
        let capture_id = publish(
            &bindings,
            &args,
            CaptureTarget::Window {
                pid: 8,
                window_id: 13,
            },
            (4, 3),
            (8, 6),
        );
        let mut dispatches = 0;
        let refusal = admit_window(&bindings, &capture_id, &args, (8, 13), 1.25, 1.5, (9, 6));
        if refusal.is_ok() {
            dispatches += 1;
        }
        assert_eq!(dispatches, 0);
        assert_eq!(
            refusal.unwrap_err().fields()["code"],
            "capture_frame_mismatch"
        );
        assert_eq!(
            admit_window(&bindings, &capture_id, &args, (8, 13), 1.25, 1.5, (8, 6)).unwrap(),
            (2.5, 3.0)
        );
        assert!(service
            .read_for_perception(
                service.parse_capture_id(&capture_id).unwrap(),
                &service.session_binding(args.session()).unwrap()
            )
            .is_err());
    }
}

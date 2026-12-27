// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The one place that turns window-local screenshot pixels into screen
//! coordinates for the pixel rungs (`click`, `drag`, `scroll`).
//!
//! Issue #2237: each of those tools carried a byte-identical copy of this
//! translation, and every copy silently reinterpreted window-local pixels as
//! screen-absolute when `window_bounds_by_id` returned `None`. A dismissed
//! Open/Save panel's coordinates then landed on whatever was behind it — a
//! misclick reported as success. There is no safe fallback here: without the
//! window's origin there is nothing to add the local point to, so a missing or
//! stale window is a refusal.

use cua_driver_core::os_backend::Refusal;

use crate::windows::{WindowBounds, WindowDescription};

/// A window's screen origin plus the physical-pixels-per-logical-point scale
/// of its `screencapture` output.
#[derive(Debug, Clone)]
pub struct WindowPxFrame {
    pub bounds: WindowBounds,
    /// Physical capture pixels per logical point (1.0 non-Retina, 2.0 Retina).
    pub scale: f64,
    pub native_size: (u32, u32),
}

impl WindowPxFrame {
    /// The screen point and the window-local point of a window-local capture
    /// pixel. Routed clicks post the first as the event location and stamp the
    /// second as its window location, as a real click carries them.
    pub fn to_screen(&self, cx: f64, cy: f64) -> ((f64, f64), (f64, f64)) {
        let (lx, ly) = (cx / self.scale, cy / self.scale);
        ((self.bounds.x + lx, self.bounds.y + ly), (lx, ly))
    }
}

/// Refuse a window-local point outside the window at `bounds`.
pub fn refuse_outside(
    tool: &str,
    wid: u32,
    (lx, ly): (f64, f64),
    bounds: &WindowBounds,
) -> Result<(), Refusal> {
    if lx >= 0.0 && ly >= 0.0 && lx <= bounds.width && ly <= bounds.height {
        return Ok(());
    }
    Err(Refusal::failed(format!(
        "{tool}: window-local point ({lx:.1}, {ly:.1}) pt lies outside window {wid}'s \
         {:.0}×{:.0} pt frame; background delivery refused. Re-read coordinates from a fresh \
         get_window_state screenshot.",
        bounds.width, bounds.height
    )))
}

/// Why a window-local pixel action cannot be translated.
#[derive(Debug, Clone, PartialEq)]
pub enum PxFrameError {
    /// WindowServer has no usable frame for this id: it was closed, the id is
    /// stale or fabricated, or the record carries degenerate `0×0` bounds
    /// (`windows.rs`'s missing-`kCGWindowBounds` default), which would make
    /// the window origin indistinguishable from the screen origin.
    WindowNotFound { window_id: u32 },
    /// The current capture could not be obtained or decoded, so its pixel
    /// coordinate system cannot be proven against the WindowServer frame.
    CaptureUnavailable { window_id: u32, reason: String },
    /// The capture dimensions are not a coherent 1×/2× representation of the
    /// requested WindowServer frame. Dispatching with this transform would
    /// recreate #2237's wrong-surface misclick.
    FrameMismatch {
        window_id: u32,
        bounds_width: f64,
        bounds_height: f64,
        capture_width: u32,
        capture_height: u32,
        scale_x: f64,
        scale_y: f64,
    },
}

/// Validate that a raw window capture and its WindowServer bounds describe one
/// coordinate frame, returning the physical-pixels-per-point backing scale.
///
/// macOS window captures are 1× or 2×. Small rounding differences are allowed,
/// but arbitrary ratios are not: the original #2237 failure paired a parent
/// window screenshot with panel bounds and would otherwise look like a
/// plausible-but-wrong ~2.2× scale.
pub fn validate_capture_frame(
    window_id: u32,
    bounds: &WindowBounds,
    capture_px_w: u32,
    capture_px_h: u32,
) -> Result<f64, PxFrameError> {
    if bounds.width <= 0.0 || bounds.height <= 0.0 {
        return Err(PxFrameError::WindowNotFound { window_id });
    }
    let scale_x = capture_px_w as f64 / bounds.width;
    let scale_y = capture_px_h as f64 / bounds.height;
    let nearest = if (scale_x - 1.0).abs() <= (scale_x - 2.0).abs() {
        1.0
    } else {
        2.0
    };
    let coherent = scale_x.is_finite()
        && scale_y.is_finite()
        && (scale_x - scale_y).abs() <= 0.03
        && (scale_x - nearest).abs() <= 0.03
        && (scale_y - nearest).abs() <= 0.03;
    if coherent {
        Ok(nearest)
    } else {
        Err(PxFrameError::FrameMismatch {
            window_id,
            bounds_width: bounds.width,
            bounds_height: bounds.height,
            capture_width: capture_px_w,
            capture_height: capture_px_h,
            scale_x,
            scale_y,
        })
    }
}

/// Resolve the live origin and scale on a blocking worker.
pub fn resolve_window_px_frame(window_id: u32) -> Result<WindowPxFrame, PxFrameError> {
    resolve(None, window_id)
}

fn resolve_with_window(
    pid: Option<i32>,
    window_id: u32,
) -> Result<(WindowPxFrame, WindowDescription), PxFrameError> {
    let window = crate::windows::describe_window(window_id)
        .filter(|window| valid_window_info(window, pid))
        .ok_or(PxFrameError::WindowNotFound { window_id })?;
    let frame = frame_of(
        &window,
        || crate::capture::computed_window_size(&window),
        || capture_window_dimensions(window_id, &window),
    )?;
    Ok((frame, window))
}

fn resolve(pid: Option<i32>, window_id: u32) -> Result<WindowPxFrame, PxFrameError> {
    resolve_with_window(pid, window_id).map(|(frame, _)| frame)
}

fn valid_window_info(window: &WindowDescription, pid: Option<i32>) -> bool {
    let b = &window.bounds;
    pid.is_none_or(|pid| window.pid == pid)
        && [b.x, b.y, b.width, b.height].iter().all(|v| v.is_finite())
        && b.width > 0.
        && b.height > 0.
}

/// The pixel frame of `window`, from its bounds and display when these settle
/// it and from a capture otherwise.
///
/// The computed scale comes from the display, not from pixels, so there is no
/// capture of another surface to pair with these bounds and nothing for
/// [`validate_capture_frame`] to check. Sheets, panels and every other window
/// where a capture can disagree with the bounds (#2237, #9254) are measured
/// instead.
fn frame_of(
    window: &WindowDescription,
    computed_size: impl FnOnce() -> Option<((u32, u32), f64)>,
    captured_size: impl FnOnce() -> Result<(u32, u32), PxFrameError>,
) -> Result<WindowPxFrame, PxFrameError> {
    let bounds = window.bounds.clone();
    let (native_size, scale) = match computed_size() {
        Some(computed) => computed,
        None => {
            let (width, height) = captured_size()?;
            let scale = validate_capture_frame(window.window_id, &bounds, width, height)?;
            ((width, height), scale)
        }
    };
    Ok(WindowPxFrame {
        bounds,
        scale,
        native_size,
    })
}

fn capture_window_dimensions(
    window_id: u32,
    info: &WindowDescription,
) -> Result<(u32, u32), PxFrameError> {
    let off_space = crate::windows::on_current_space_for_description(info) == Some(false);
    let deadline = std::time::Instant::now() + crate::capture::DEFAULT_WINDOW_CAPTURE_TIMEOUT;
    crate::capture::screenshot_window_within(info, deadline, off_space, 0)
        .map(|shot| shot.native_size)
        .map_err(|failure| PxFrameError::CaptureUnavailable {
            window_id,
            reason: failure.reason,
        })
}

/// The shared refusal for a pixel action whose window cannot be framed.
pub fn refusal(error: &PxFrameError) -> Refusal {
    match error {
        PxFrameError::WindowNotFound { window_id } => Refusal::reported(
            format!(
                "window_id {window_id} has no live frame, so window-local pixels cannot be \
             translated to screen coordinates. Refusing to dispatch — treating them as \
             screen-absolute would act on whatever is behind the closed window. Call \
             list_windows for a current window_id, then re-snapshot with get_window_state."
            ),
            error_structured(error),
        ),
        PxFrameError::CaptureUnavailable { window_id, reason } => Refusal::reported(
            format!(
                "window_id {window_id}'s current capture is unavailable ({reason}), so its \
                 pixel coordinate frame cannot be verified. Refusing to dispatch. Act by \
                 element_token, and call check_permissions if every capture fails."
            ),
            error_structured(error),
        ),
        PxFrameError::FrameMismatch {
            window_id,
            bounds_width,
            bounds_height,
            capture_width,
            capture_height,
            scale_x,
            scale_y,
        } => Refusal::reported(
            format!(
                "window_id {window_id}'s capture is {capture_width}x{capture_height}, but its \
             WindowServer bounds are {bounds_width:.2}x{bounds_height:.2} points \
             (scale_x={scale_x:.4}, scale_y={scale_y:.4}). These are not one coherent \
             1x/2x frame. Refusing to dispatch. Read the window again with get_window_state, or \
             act by element_token."
            ),
            error_structured(error),
        ),
    }
}

/// Structured form shared by action refusals and a successful state snapshot
/// whose optional screenshot could not be proven. The latter must keep its AX
/// payload rather than turning a capture problem into a total perception
/// failure.
pub fn error_structured(error: &PxFrameError) -> serde_json::Value {
    match error {
        PxFrameError::WindowNotFound { window_id } => serde_json::json!({
            "code": "px_window_not_found",
            "window_id": window_id,
            "suggestion": "refusing to interpret window-local pixels as screen-absolute; \
                           call list_windows for a current window_id"
        }),
        PxFrameError::CaptureUnavailable { window_id, reason } => serde_json::json!({
            "code": "px_capture_unavailable",
            "window_id": window_id,
            "reason": reason,
            "suggestion": "re-snapshot the window after capture permission/state recovers"
        }),
        PxFrameError::FrameMismatch {
            window_id,
            bounds_width,
            bounds_height,
            capture_width,
            capture_height,
            scale_x,
            scale_y,
        } => serde_json::json!({
            "code": "px_frame_mismatch",
            "window_id": window_id,
            "window_bounds": {
                "width": bounds_width,
                "height": bounds_height
            },
            "capture_size": {
                "width": capture_width,
                "height": capture_height
            },
            "scale_x": scale_x,
            "scale_y": scale_y,
            "suggestion": "re-list and re-snapshot the exact window; do not reuse coordinates \
                           from a different surface"
        }),
    }
}

/// Resolve the frame off the async path, mapping both the task error and the
/// refusal onto a `Refusal` the caller can return directly.
pub async fn resolve_or_refuse(pid: i32, window_id: u32) -> Result<WindowPxFrame, Refusal> {
    resolve_or_refuse_with_window(pid, window_id)
        .await
        .map(|(frame, _)| frame)
}

/// [`resolve_or_refuse`], with the window the frame was read from.
pub(crate) async fn resolve_or_refuse_with_window(
    pid: i32,
    window_id: u32,
) -> Result<(WindowPxFrame, WindowDescription), Refusal> {
    match cua_driver_core::desktop_state::spawn_blocking(move || {
        resolve_with_window(Some(pid), window_id)
    })
    .await
    {
        Ok(Ok(resolved)) => Ok(resolved),
        Ok(Err(e)) => Err(refusal(&e)),
        Err(e) => Err(Refusal::failed(format!(
            "window frame lookup for window_id {window_id} failed: {e}. Not dispatching."
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(scale: f64) -> WindowPxFrame {
        WindowPxFrame {
            bounds: WindowBounds {
                x: 100.0,
                y: 580.0,
                width: 500.0,
                height: 500.0,
            },
            scale,
            native_size: ((500. * scale) as u32, (500. * scale) as u32),
        }
    }

    #[test]
    fn resolves_window_local_pixels_to_screen_at_each_scale() {
        let expected = ((130.0, 620.0), (30.0, 40.0));
        assert_eq!(frame(1.0).to_screen(30.0, 40.0), expected);
        // A point 60 capture px in is 30 pt in.
        assert_eq!(frame(2.0).to_screen(60.0, 80.0), expected);
    }

    #[test]
    fn backing_scale_detects_retina_capture() {
        let b = frame(1.0).bounds;
        assert_eq!(validate_capture_frame(11, &b, 1000, 1000).unwrap(), 2.0);
    }

    #[test]
    fn backing_scale_is_one_for_point_sized_capture() {
        let b = frame(1.0).bounds;
        assert_eq!(validate_capture_frame(11, &b, 500, 500).unwrap(), 1.0);
    }

    #[test]
    fn backing_scale_never_divides_by_zero_bounds() {
        // windows.rs defaults absent kCGWindowBounds to 0×0.
        let mut b = frame(1.0).bounds;
        b.width = 0.0;
        assert_eq!(
            validate_capture_frame(11, &b, 1000, 1000),
            Err(PxFrameError::WindowNotFound { window_id: 11 })
        );
    }

    #[test]
    fn capture_narrower_than_bounds_is_a_mismatch() {
        let b = frame(1.0).bounds;
        assert!(matches!(
            validate_capture_frame(11, &b, 250, 250),
            Err(PxFrameError::FrameMismatch { .. })
        ));
    }

    #[test]
    fn parent_capture_cannot_masquerade_as_a_panel_scale() {
        let bounds = WindowBounds {
            x: 72.0,
            y: 88.0,
            width: 880.0,
            height: 448.0,
        };
        assert!(matches!(
            validate_capture_frame(55, &bounds, 1920, 960),
            Err(PxFrameError::FrameMismatch { .. })
        ));
    }

    #[test]
    fn a_window_that_is_gone_or_owned_by_another_app_is_refused_before_any_capture() {
        let refused = |pid, window_id| {
            assert_eq!(
                resolve(pid, window_id).unwrap_err(),
                PxFrameError::WindowNotFound { window_id }
            );
        };
        refused(None, u32::MAX);
        // This test process owns no window, so any listed one is foreign.
        if let Some(window) = crate::windows::on_screen_descriptions().first() {
            refused(Some(std::process::id() as i32), window.window_id);
        }
    }

    /// Locks the exact regression: a stale window_id used to fall through to
    /// "treat x,y as screen coordinates".
    #[test]
    fn missing_window_refuses_instead_of_treating_local_as_screen_px() {
        let refused = refusal(&PxFrameError::WindowNotFound { window_id: 67340 });
        let structured = refused.fields();
        assert_eq!(structured["code"], "px_window_not_found");
        assert_eq!(structured["window_id"], 67340);
        assert!(
            structured["suggestion"]
                .as_str()
                .unwrap()
                .contains("list_windows"),
            "the refusal must name the retry path"
        );
    }

    #[test]
    fn a_computed_size_spares_the_capture_and_a_captured_one_must_match_the_bounds() {
        let info = crate::windows::WindowDescription {
            window_id: 7,
            pid: 1,
            app_name: String::new(),
            title: String::new(),
            bounds: WindowBounds {
                x: 10.0,
                y: 20.0,
                width: 400.0,
                height: 300.0,
            },
            layer: 0,
            is_on_screen: true,
            alpha: 1.0,
        };
        let computed = frame_of(
            &info,
            || Some(((800, 600), 2.0)),
            || panic!("no capture is needed"),
        );
        assert_eq!(computed.unwrap().scale, 2.0);
        let captured = |size| frame_of(&info, || None, || Ok(size));
        assert_eq!(captured((400, 300)).unwrap().scale, 1.0);
        assert!(matches!(
            captured((1100, 900)),
            Err(PxFrameError::FrameMismatch { .. })
        ));
    }
}

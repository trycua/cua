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

use cua_driver_core::protocol::ToolResult;

use crate::windows::WindowBounds;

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
) -> Result<(), ToolResult> {
    if lx >= 0.0 && ly >= 0.0 && lx <= bounds.width && ly <= bounds.height {
        return Ok(());
    }
    Err(ToolResult::error(format!(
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

/// Which tier supplied a resolved [`WindowPxFrame`]'s native pixel dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PxFrameSource {
    Cached,
    Computed,
    Captured,
}

impl PxFrameSource {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Cached => "cached",
            Self::Computed => "computed",
            Self::Captured => "captured",
        }
    }
}

/// Outcome of inspecting the cached snapshot capture plan before falling back
/// to `computed_window_size` or a live capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CachedDimensionsLookup {
    /// A usable cached dimension pair.
    Hit((u32, u32)),
    /// No usable cached entry (miss, ineligible, or unverified snapshot);
    /// `computed_window_size` may still resolve the frame without a capture.
    Miss,
    /// A shared background certainty guard failed (attached child or
    /// unreadable parent, Open/Save panel, missing direct-capture consent, or
    /// revoked Screen Recording). `computed_window_size` enforces the same
    /// predicates and would return `None`, so skip it straight to capture.
    GuardFailed,
}

fn resolve_with_info(
    pid: Option<i32>,
    window_id: u32,
) -> Result<
    (
        WindowPxFrame,
        PxFrameSource,
        crate::windows::WindowDescription,
    ),
    PxFrameError,
> {
    let info = crate::windows::describe_window(window_id)
        .filter(|w| valid_window_info(w, pid))
        .ok_or(PxFrameError::WindowNotFound { window_id })?;
    let (frame, source) = resolve_frame_for_info(window_id, &info)?;
    Ok((frame, source, info))
}

fn resolve(pid: Option<i32>, window_id: u32) -> Result<WindowPxFrame, PxFrameError> {
    resolve_with_info(pid, window_id).map(|(frame, _, _)| frame)
}

fn valid_window_info(window: &crate::windows::WindowDescription, pid: Option<i32>) -> bool {
    pid.is_none_or(|pid| window.pid == pid) && window.bounds.width > 0. && window.bounds.height > 0.
}

fn cached_dimensions_eligible(info: &crate::windows::WindowDescription, foreground: bool) -> bool {
    foreground || (info.layer == 0 && info.is_on_screen && info.alpha > 0.0)
}

fn cached_dimensions_for_window_with(
    info: &crate::windows::WindowDescription,
    foreground: bool,
    cached: impl FnOnce(
        &crate::windows::WindowDescription,
    ) -> Option<crate::capture::CachedWindowDimensions>,
    query_parent: impl FnOnce(&crate::windows::WindowDescription) -> Option<Option<u32>>,
    is_open_save_panel: impl FnOnce(&crate::windows::WindowDescription) -> bool,
    has_direct_capture_consent: impl FnOnce() -> bool,
    screen_recording_granted: impl FnOnce() -> bool,
) -> CachedDimensionsLookup {
    if !cached_dimensions_eligible(info, foreground) {
        return CachedDimensionsLookup::Miss;
    }
    let Some(entry) = cached(info) else {
        return CachedDimensionsLookup::Miss;
    };
    if !foreground {
        if !entry.verified_snapshot {
            return CachedDimensionsLookup::Miss;
        }
        if query_parent(info) != Some(None)
            || is_open_save_panel(info)
            || !has_direct_capture_consent()
            || !screen_recording_granted()
        {
            return CachedDimensionsLookup::GuardFailed;
        }
    }
    CachedDimensionsLookup::Hit(entry.size)
}

/// Reuse `capture::cached_window_dimensions` (which validates exact
/// `WindowCaptureIdentity`: mode, PID, layer, visibility, bounds, display, and
/// backing scale) in both foreground and background modes. In background mode,
/// off-screen, non-layer-0, transparent, and unverified-snapshot windows return
/// [`CachedDimensionsLookup::Miss`] so `computed_window_size` may still resolve
/// them; attached-child (or unreadable-parent), Open/Save panel, unconsented,
/// and ungranted Screen Recording windows return
/// [`CachedDimensionsLookup::GuardFailed`] so the caller skips directly to
/// `capture_window_dimensions` without repeating those shared predicates
/// (matching `#10390`, `#2237`, and `#9254`).
fn cached_dimensions_for_window(
    info: &crate::windows::WindowDescription,
) -> CachedDimensionsLookup {
    cached_dimensions_for_window_with(
        info,
        cua_driver_core::desktop_state::DesktopMode::foreground(),
        crate::capture::cached_window_dimensions,
        crate::capture::query_window_parent_cached,
        crate::windows::is_open_save_panel,
        || crate::capture::refuse_without_direct_capture_consent().is_ok(),
        crate::permissions::status::screen_recording_granted_cached,
    )
}

fn resolve_frame_for_info(
    window_id: u32,
    info: &crate::windows::WindowDescription,
) -> Result<(WindowPxFrame, PxFrameSource), PxFrameError> {
    resolve_frame_for_info_with(
        window_id,
        info,
        || cached_dimensions_for_window(info),
        || crate::capture::computed_window_size(info),
        || capture_window_dimensions(window_id, info),
    )
}

fn resolve_frame_for_info_with(
    window_id: u32,
    info: &crate::windows::WindowDescription,
    cached_size: impl FnOnce() -> CachedDimensionsLookup,
    computed_size: impl FnOnce() -> Option<((u32, u32), f64)>,
    capture_size: impl FnOnce() -> Result<(u32, u32), PxFrameError>,
) -> Result<(WindowPxFrame, PxFrameSource), PxFrameError> {
    let cached = cached_size();
    // The computed scale comes from the display, not from pixels, so there is
    // no capture of another surface to pair with these bounds and nothing for
    // `validate_capture_frame` to check. Sheets, panels and every other window
    // where a capture can disagree with the bounds (#2237, #9254) are measured
    // below instead. Skip `computed_size` when a shared background guard
    // already failed during `cached_size`.
    if cached == CachedDimensionsLookup::Miss {
        if let Some((native_size, scale)) = computed_size() {
            return Ok((
                WindowPxFrame {
                    bounds: info.bounds.clone(),
                    scale,
                    native_size,
                },
                PxFrameSource::Computed,
            ));
        }
    }
    // Keep raw pixels on a miss. Encoding a PNG to immediately decode its
    // dimensions used to dominate this branch.
    let (native_size, source) = match cached {
        CachedDimensionsLookup::Hit(size) => (size, PxFrameSource::Cached),
        CachedDimensionsLookup::Miss | CachedDimensionsLookup::GuardFailed => {
            (capture_size()?, PxFrameSource::Captured)
        }
    };
    let bounds = info.bounds.clone();
    let scale = validate_capture_frame(window_id, &bounds, native_size.0, native_size.1)?;
    Ok((
        WindowPxFrame {
            bounds,
            scale,
            native_size,
        },
        source,
    ))
}

fn capture_window_dimensions(
    window_id: u32,
    info: &crate::windows::WindowDescription,
) -> Result<(u32, u32), PxFrameError> {
    let off_space = crate::windows::on_current_space_for_description(info) == Some(false);
    let deadline = std::time::Instant::now() + crate::capture::DEFAULT_WINDOW_CAPTURE_TIMEOUT;
    crate::capture::screenshot_window_image_within(
        window_id,
        deadline,
        off_space,
        Some(info.clone()),
        0,
    )
    .result
    .and_then(|raw| raw.dimensions())
    .map_err(|e| PxFrameError::CaptureUnavailable {
        window_id,
        reason: e.to_string(),
    })
}

type ResolvedOnScreenFrame = (
    WindowPxFrame,
    PxFrameSource,
    crate::windows::WindowDescription,
    Option<Vec<crate::windows::WindowDescription>>,
);

fn resolve_with_on_screen_via(
    pid: Option<i32>,
    window_id: u32,
    list_on_screen: impl FnOnce() -> Vec<crate::windows::WindowDescription>,
    describe: impl FnOnce(u32) -> Option<crate::windows::WindowDescription>,
    cached_size: impl FnOnce(&crate::windows::WindowDescription) -> CachedDimensionsLookup,
    computed_size: impl FnOnce(&crate::windows::WindowDescription) -> Option<((u32, u32), f64)>,
    capture_size: impl FnOnce(&crate::windows::WindowDescription) -> Result<(u32, u32), PxFrameError>,
) -> Result<ResolvedOnScreenFrame, PxFrameError> {
    if window_id == 0 {
        return Err(PxFrameError::WindowNotFound { window_id });
    }
    let listed = list_on_screen();
    let (info, from_listed) = match listed
        .iter()
        .find(|w| w.window_id == window_id && w.layer >= 0)
        .cloned()
    {
        Some(info) => (info, true),
        None => (
            describe(window_id).ok_or(PxFrameError::WindowNotFound { window_id })?,
            false,
        ),
    };
    if !valid_window_info(&info, pid) {
        return Err(PxFrameError::WindowNotFound { window_id });
    }
    let (frame, source) = resolve_frame_for_info_with(
        window_id,
        &info,
        || cached_size(&info),
        || computed_size(&info),
        || capture_size(&info),
    )?;
    // Discard `listed` whenever we fell back to a screenshot capture (which
    // may have blocked/yielded) or to `describe_window` (meaning `window_id`
    // was absent from `listed` at layer >= 0), so downstream occlusion checks
    // always read fresh.
    let captured = source == PxFrameSource::Captured;
    Ok((
        frame,
        source,
        info,
        (from_listed && !captured).then_some(listed),
    ))
}

/// The shared refusal for a pixel action whose window cannot be framed.
pub fn refusal(error: &PxFrameError) -> ToolResult {
    match error {
        PxFrameError::WindowNotFound { window_id } => ToolResult::error(format!(
            "window_id {window_id} has no live frame, so window-local pixels cannot be \
             translated to screen coordinates. Refusing to dispatch — treating them as \
             screen-absolute would act on whatever is behind the closed window. Call \
             list_windows for a current window_id, then re-snapshot with get_window_state."
        ))
        .with_structured(error_structured(error)),
        PxFrameError::CaptureUnavailable { window_id, reason } => ToolResult::error(format!(
            "window_id {window_id}'s current capture is unavailable ({reason}), so its \
                 pixel coordinate frame cannot be verified. Refusing to dispatch. Act by \
                 element_token, and call check_permissions if every capture fails."
        ))
        .with_structured(error_structured(error)),
        PxFrameError::FrameMismatch {
            window_id,
            bounds_width,
            bounds_height,
            capture_width,
            capture_height,
            scale_x,
            scale_y,
        } => ToolResult::error(format!(
            "window_id {window_id}'s capture is {capture_width}x{capture_height}, but its \
             WindowServer bounds are {bounds_width:.2}x{bounds_height:.2} points \
             (scale_x={scale_x:.4}, scale_y={scale_y:.4}). These are not one coherent \
             1x/2x frame. Refusing to dispatch. Read the window again with get_window_state, or \
             act by element_token."
        ))
        .with_structured(error_structured(error)),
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
/// refusal onto a `ToolResult` the caller can return directly.
pub async fn resolve_or_refuse(pid: i32, window_id: u32) -> Result<WindowPxFrame, ToolResult> {
    resolve_or_refuse_with_info_and_source(pid, window_id)
        .await
        .map(|(frame, _, _)| frame)
}

/// Like [`resolve_or_refuse`], returning the resolution tier and verified
/// `WindowDescription` so callers can record telemetry and seed a
/// request-scoped `ActionWindowSnapshot` without a second `describe_window`
/// IPC in the background gate.
pub(crate) async fn resolve_or_refuse_with_info_and_source(
    pid: i32,
    window_id: u32,
) -> Result<
    (
        WindowPxFrame,
        PxFrameSource,
        crate::windows::WindowDescription,
    ),
    ToolResult,
> {
    match cua_driver_core::desktop_state::spawn_blocking(move || {
        resolve_with_info(Some(pid), window_id)
    })
    .await
    {
        Ok(Ok(resolved)) => Ok(resolved),
        Ok(Err(e)) => Err(refusal(&e)),
        Err(e) => Err(ToolResult::error(format!(
            "window frame lookup for window_id {window_id} failed: {e}. Not dispatching."
        ))),
    }
}

/// Like [`resolve_or_refuse_with_info_and_source`], capturing
/// `on_screen_descriptions()` once and extracting `window_id` from it so
/// background pixel clicks do not issue separate `describe_window` and
/// `on_screen_descriptions` IPCs.
///
/// Falls back to `describe_window` when `window_id` is absent from the
/// on-screen layer `>= 0` list, and returns an empty `OnScreenWindows` if a
/// screenshot capture or `describe_window` fallback was needed.
pub(crate) async fn resolve_or_refuse_with_on_screen(
    pid: i32,
    window_id: u32,
) -> Result<
    (
        WindowPxFrame,
        PxFrameSource,
        crate::windows::WindowDescription,
        crate::windows::OnScreenWindows,
    ),
    ToolResult,
> {
    match cua_driver_core::desktop_state::spawn_blocking(move || {
        let snap = cua_driver_core::desktop_state::desktop().snapshot();
        let stamp = (snap.windows_epoch, snap.epoch);
        let (frame, source, info, listed) = resolve_with_on_screen_via(
            Some(pid),
            window_id,
            crate::windows::on_screen_descriptions,
            crate::windows::describe_window,
            cached_dimensions_for_window,
            crate::capture::computed_window_size,
            |info| capture_window_dimensions(window_id, info),
        )?;
        let on_screen = match listed {
            Some(windows) => crate::windows::OnScreenWindows::from_captured(windows, stamp),
            None => crate::windows::OnScreenWindows::default(),
        };
        Ok((frame, source, info, on_screen))
    })
    .await
    {
        Ok(Ok(resolved)) => Ok(resolved),
        Ok(Err(e)) => Err(refusal(&e)),
        Err(e) => Err(ToolResult::error(format!(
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
        if let Some(window) = crate::windows::all_windows_any_layer().first() {
            refused(Some(std::process::id() as i32), window.window_id);
        }
    }

    /// Locks the exact regression: a stale window_id used to fall through to
    /// "treat x,y as screen coordinates".
    #[test]
    fn missing_window_refuses_instead_of_treating_local_as_screen_px() {
        let refused = refusal(&PxFrameError::WindowNotFound { window_id: 67340 });
        assert_eq!(refused.is_error, Some(true));
        let structured = refused.structured_content.expect("structured refusal");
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
    fn px_frame_with_on_screen_reuses_listed_window_and_falls_back_for_offscreen() {
        let make = |id, pid, layer, is_on_screen| crate::windows::WindowDescription {
            window_id: id,
            pid,
            app_name: "App".into(),
            title: "Main".into(),
            bounds: WindowBounds {
                x: 10.0,
                y: 20.0,
                width: 400.0,
                height: 300.0,
            },
            layer,
            is_on_screen,
            alpha: 1.0,
        };

        // On-screen layer-0 window: 1 list call, 0 describe calls, snapshot retained.
        let mut list_calls = 0usize;
        let on_screen = make(10, 42, 0, true);
        let (frame, source, info, kept) = resolve_with_on_screen_via(
            Some(42),
            10,
            || {
                list_calls += 1;
                vec![on_screen.clone()]
            },
            |_| panic!("must not call describe_window when window is listed at layer >= 0"),
            |_| CachedDimensionsLookup::Miss,
            |_| Some(((800, 600), 2.0)),
            |_| panic!("must not capture when computed_window_size succeeds"),
        )
        .expect("resolved from on-screen list");
        assert_eq!(list_calls, 1);
        assert_eq!(source, PxFrameSource::Computed);
        assert_eq!(frame.scale, 2.0);
        assert_eq!(info.window_id, 10);
        assert_eq!(kept.as_ref().map(Vec::len), Some(1));

        // Capture fallback discards the pre-capture on-screen list.
        let (_, capture_source, _, kept_after_capture) = resolve_with_on_screen_via(
            Some(42),
            10,
            || vec![on_screen.clone()],
            |_| panic!("must not call describe_window"),
            |_| CachedDimensionsLookup::Miss,
            |_| None,
            |_| Ok((800, 600)),
        )
        .expect("resolved via capture");
        assert_eq!(capture_source, PxFrameSource::Captured);
        assert!(kept_after_capture.is_none());

        // Off-screen window falls back to describe_window and discards the list.
        let mut describe_calls = 0usize;
        let off_screen = make(11, 42, 0, false);
        let (_, _, info, kept_offscreen) = resolve_with_on_screen_via(
            Some(42),
            11,
            Vec::new,
            |id| {
                describe_calls += 1;
                assert_eq!(id, 11);
                Some(off_screen.clone())
            },
            |_| CachedDimensionsLookup::Miss,
            |_| Some(((400, 300), 1.0)),
            |_| panic!("no capture expected"),
        )
        .expect("resolved via describe_window fallback");
        assert_eq!(describe_calls, 1);
        assert_eq!(info.window_id, 11);
        assert!(kept_offscreen.is_none());

        // layer < 0 entry in the list falls back to describe_window.
        let mut neg_describe_calls = 0usize;
        let neg_layer = make(12, 42, -1, true);
        let _ = resolve_with_on_screen_via(
            Some(42),
            12,
            || vec![neg_layer.clone()],
            |_| {
                neg_describe_calls += 1;
                Some(neg_layer.clone())
            },
            |_| CachedDimensionsLookup::Miss,
            |_| Some(((400, 300), 1.0)),
            |_| panic!("no capture expected"),
        )
        .expect("resolved layer < 0 via describe_window");
        assert_eq!(neg_describe_calls, 1);

        // Foreign pid refuses with WindowNotFound.
        assert_eq!(
            resolve_with_on_screen_via(
                Some(99),
                10,
                || vec![on_screen],
                |_| None,
                |_| CachedDimensionsLookup::Miss,
                |_| Some(((800, 600), 2.0)),
                |_| panic!("no capture expected"),
            )
            .unwrap_err(),
            PxFrameError::WindowNotFound { window_id: 10 }
        );

        // Zero window id refuses without calling list_on_screen.
        assert_eq!(
            resolve_with_on_screen_via(
                Some(42),
                0,
                || panic!("zero id must not query on-screen list"),
                |_| panic!("zero id must not call describe_window"),
                |_| CachedDimensionsLookup::Miss,
                |_| None,
                |_| panic!("no capture expected"),
            )
            .unwrap_err(),
            PxFrameError::WindowNotFound { window_id: 0 }
        );
    }

    #[test]
    fn background_mode_reuses_validated_cached_dimensions_and_rejects_unsafe_windows() {
        use crate::capture::CachedWindowDimensions;

        let make = |layer, is_on_screen, alpha| crate::windows::WindowDescription {
            window_id: 77,
            pid: 42,
            app_name: "App".into(),
            title: "Main".into(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            layer,
            is_on_screen,
            alpha,
        };
        let verified = |size| CachedWindowDimensions {
            size,
            verified_snapshot: true,
        };
        let unverified = CachedWindowDimensions {
            size: (800, 600),
            verified_snapshot: false,
        };

        // Normal on-screen layer-0 top-level window in background mode with a
        // verified snapshot, consent, and Screen Recording hits cached dimensions
        // and skips both `computed_window_size` and `capture_window_dimensions`.
        let normal = make(0, true, 1.0);
        let dims = cached_dimensions_for_window_with(
            &normal,
            false,
            |_| Some(verified((800, 600))),
            |_| Some(None),
            |_| false,
            || true,
            || true,
        );
        assert_eq!(dims, CachedDimensionsLookup::Hit((800, 600)));
        let (resolved, source) = resolve_frame_for_info_with(
            77,
            &normal,
            || dims,
            || panic!("must not call computed_window_size on cached hit"),
            || panic!("must not capture on cached hit"),
        )
        .expect("resolved from cached dimensions");
        assert_eq!(source, PxFrameSource::Cached);
        assert_eq!(resolved.scale, 2.0);
        assert_eq!(resolved.native_size, (800, 600));

        // Mismatched cached dimensions (e.g. parent-sized frame) still fail closed.
        let mismatch = resolve_frame_for_info_with(
            77,
            &normal,
            || {
                cached_dimensions_for_window_with(
                    &normal,
                    false,
                    |_| Some(verified((1920, 960))),
                    |_| Some(None),
                    |_| false,
                    || true,
                    || true,
                )
            },
            || panic!("must not fall back on incoherent cached dimensions"),
            || panic!("must not capture on incoherent cached dimensions"),
        );
        assert!(matches!(mismatch, Err(PxFrameError::FrameMismatch { .. })));

        // Cache miss (identity mismatch in `cached_window_dimensions`) skips all
        // background hit-path guards.
        assert_eq!(
            cached_dimensions_for_window_with(
                &normal,
                false,
                |_| None,
                |_| panic!("must not query parent on cache miss"),
                |_| panic!("must not probe Open/Save panel on cache miss"),
                || panic!("must not check consent on cache miss"),
                || panic!("must not check Screen Recording on cache miss"),
            ),
            CachedDimensionsLookup::Miss
        );

        // Unverified cached snapshot fails closed before probing parent/panel/TCC.
        assert_eq!(
            cached_dimensions_for_window_with(
                &normal,
                false,
                |_| Some(unverified),
                |_| panic!("must not query parent for unverified snapshot"),
                |_| panic!("must not probe Open/Save panel for unverified snapshot"),
                || panic!("must not check consent for unverified snapshot"),
                || panic!("must not check Screen Recording for unverified snapshot"),
            ),
            CachedDimensionsLookup::Miss
        );

        // Attached child/sheet window or unavailable parent query fails closed
        // and marks `GuardFailed` so `computed_window_size` is skipped.
        for parent in [Some(Some(99)), None] {
            assert_eq!(
                cached_dimensions_for_window_with(
                    &normal,
                    false,
                    |_| Some(verified((800, 600))),
                    |_| parent,
                    |_| panic!("must not probe Open/Save panel for parent {parent:?}"),
                    || panic!("must not check consent for parent {parent:?}"),
                    || panic!("must not check Screen Recording for parent {parent:?}"),
                ),
                CachedDimensionsLookup::GuardFailed
            );
        }

        // Open/Save panel fails closed before checking consent or Screen Recording.
        assert_eq!(
            cached_dimensions_for_window_with(
                &normal,
                false,
                |_| Some(verified((800, 600))),
                |_| Some(None),
                |_| true,
                || panic!("must not check consent for Open/Save panel"),
                || panic!("must not check Screen Recording for Open/Save panel"),
            ),
            CachedDimensionsLookup::GuardFailed
        );

        // Missing direct-capture consent fails closed before checking Screen Recording.
        assert_eq!(
            cached_dimensions_for_window_with(
                &normal,
                false,
                |_| Some(verified((800, 600))),
                |_| Some(None),
                |_| false,
                || false,
                || panic!("must not check Screen Recording without consent"),
            ),
            CachedDimensionsLookup::GuardFailed
        );

        // Revoked Screen Recording fails closed.
        assert_eq!(
            cached_dimensions_for_window_with(
                &normal,
                false,
                |_| Some(verified((800, 600))),
                |_| Some(None),
                |_| false,
                || true,
                || false,
            ),
            CachedDimensionsLookup::GuardFailed
        );

        // Non-layer-0, off-screen, and transparent windows are ineligible for
        // background cached-dimension reuse and skip the cache lookup entirely.
        for unsafe_win in [make(3, true, 1.0), make(0, false, 1.0), make(0, true, 0.0)] {
            assert_eq!(
                cached_dimensions_for_window_with(
                    &unsafe_win,
                    false,
                    |_| panic!("ineligible background window must skip cached lookup"),
                    |_| panic!("ineligible background window must skip parent lookup"),
                    |_| panic!("ineligible background window must skip panel lookup"),
                    || panic!("ineligible background window must skip consent lookup"),
                    || panic!("ineligible background window must skip Screen Recording lookup"),
                ),
                CachedDimensionsLookup::Miss
            );
            // Foreground mode preserves existing unconditional cached reuse
            // without running background-only guards.
            assert_eq!(
                cached_dimensions_for_window_with(
                    &unsafe_win,
                    true,
                    |_| Some(unverified),
                    |_| panic!("foreground reuse must not query parent"),
                    |_| panic!("foreground reuse must not probe Open/Save panel"),
                    || panic!("foreground reuse must not check consent"),
                    || panic!("foreground reuse must not check Screen Recording"),
                ),
                CachedDimensionsLookup::Hit((800, 600))
            );
        }
    }

    #[test]
    fn px_frame_evaluates_shared_guards_once_and_skips_computed_on_guard_failure() {
        use crate::capture::CachedWindowDimensions;
        use std::cell::Cell;

        let normal = crate::windows::WindowDescription {
            window_id: 88,
            pid: 42,
            app_name: "App".into(),
            title: "Main".into(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            layer: 0,
            is_on_screen: true,
            alpha: 1.0,
        };
        let verified = CachedWindowDimensions {
            size: (800, 600),
            verified_snapshot: true,
        };

        // Case 1: parent query returns None -> evaluated once, computed skipped,
        // falls straight through to capture.
        let parent_calls = Cell::new(0usize);
        let panel_calls = Cell::new(0usize);
        let capture_calls = Cell::new(0usize);
        let (frame, source) = resolve_frame_for_info_with(
            88,
            &normal,
            || {
                cached_dimensions_for_window_with(
                    &normal,
                    false,
                    |_| Some(verified),
                    |_| {
                        parent_calls.set(parent_calls.get() + 1);
                        None
                    },
                    |_| {
                        panel_calls.set(panel_calls.get() + 1);
                        false
                    },
                    || true,
                    || true,
                )
            },
            || panic!("computed_window_size must be skipped when parent guard fails"),
            || {
                capture_calls.set(capture_calls.get() + 1);
                Ok((800, 600))
            },
        )
        .expect("captured after parent guard failure");
        assert_eq!(parent_calls.get(), 1);
        assert_eq!(panel_calls.get(), 0);
        assert_eq!(capture_calls.get(), 1);
        assert_eq!(source, PxFrameSource::Captured);
        assert_eq!(frame.scale, 2.0);

        // Case 2: Open/Save panel returns true -> each evaluated once, computed skipped.
        let parent_calls = Cell::new(0usize);
        let panel_calls = Cell::new(0usize);
        let (_, source) = resolve_frame_for_info_with(
            88,
            &normal,
            || {
                cached_dimensions_for_window_with(
                    &normal,
                    false,
                    |_| Some(verified),
                    |_| {
                        parent_calls.set(parent_calls.get() + 1);
                        Some(None)
                    },
                    |_| {
                        panel_calls.set(panel_calls.get() + 1);
                        true
                    },
                    || true,
                    || true,
                )
            },
            || panic!("computed_window_size must be skipped when Open/Save panel guard fails"),
            || Ok((800, 600)),
        )
        .expect("captured after panel guard failure");
        assert_eq!(parent_calls.get(), 1);
        assert_eq!(panel_calls.get(), 1);
        assert_eq!(source, PxFrameSource::Captured);

        // Case 3: unverified cached snapshot -> guards skipped on cached lookup,
        // `computed_window_size` still runs and resolves without capture.
        let (_, source) = resolve_frame_for_info_with(
            88,
            &normal,
            || {
                cached_dimensions_for_window_with(
                    &normal,
                    false,
                    |_| {
                        Some(CachedWindowDimensions {
                            size: (800, 600),
                            verified_snapshot: false,
                        })
                    },
                    |_| panic!("must not query parent for unverified snapshot"),
                    |_| panic!("must not probe panel for unverified snapshot"),
                    || true,
                    || true,
                )
            },
            || Some(((800, 600), 2.0)),
            || panic!("must not capture when computed succeeds"),
        )
        .expect("computed after unverified cached miss");
        assert_eq!(source, PxFrameSource::Computed);
    }
}

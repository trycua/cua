// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Linux adapter of `cursor_overlay::capture_exclusion`.
//!
//! X11 has no per-window capture exclusion: a root `GetImage` returns whatever
//! the server is showing, our override-redirect overlay included. The adapter
//! therefore hides the overlay around the grab:
//!
//! 1. the capture thread raises a hold and wakes the overlay owner thread;
//! 2. the owner thread empties the overlay's bounding shape, round-trips the
//!    server so the change is in effect, answers with what it knows about the
//!    pixels it last painted, and paints nothing until the hold is released;
//! 3. the capture thread lets the uncovered windows repaint, grabs the root,
//!    and releases the hold; the owner thread repaints the current frame.
//!
//! Under a compositing manager the uncovered pixels come back from the
//! windows' own buffers on the next composite. Without one the windows below
//! must answer Expose, and a slow client can leave our last frame in the
//! framebuffer. Those pixels are still exactly what the overlay uploaded, so
//! they are found by comparison and replaced with the desktop the overlay
//! recorded under them ([`scrub_residual_overlay`]) — the same save-under rule
//! the overlay's own compositing uses.
//!
//! Wayland overlays (layer-shell surface, GNOME Shell helper) are drawn by the
//! compositor into the same output the screencopy / portal capture reads, and
//! the Driver has no way to leave them out. That limitation is reported as
//! `not_excluded` instead of being papered over.

use std::sync::{Condvar, Mutex};
use std::time::Duration;

use cua_driver_core::image_utils::{CapturedImage, RgbaFrame};
use cursor_overlay::capture_exclusion::{
    capture_excluding_overlays, AgentOverlayCapture, ExclusionStart, OverlayCaptureExcluder,
    ResidualCheck,
};

/// Method names reported in `agent_overlay_capture.method`.
pub const X11_METHOD: &str = "x11_unshaped_overlay";
pub const X11_COMPOSITED_METHOD: &str = "x11_unshaped_overlay_under_compositor";
pub const X11_COMPOSITE_PIXMAP_METHOD: &str = "x11_composite_name_window_pixmap";
pub const X11_SAVE_UNDER_REPAIR: &str = "x11_save_under";

/// How long the capture thread waits for the overlay owner to hide.
const HOLD_ACK_TIMEOUT: Duration = Duration::from_millis(500);
/// Time given to the compositor, or to the windows answering Expose, before
/// the root is read. Whatever is still ours afterwards is scrubbed.
const HIDE_SETTLE: Duration = Duration::from_millis(50);

/// One rect the overlay painted: the desktop it recorded under the rect and
/// the pixels it uploaded, both row-major BGRX (`width * height * 4`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResidualPatch {
    pub x: i32,
    pub y: i32,
    pub width: usize,
    pub height: usize,
    pub under: Vec<u8>,
    pub uploaded: Vec<u8>,
}

impl ResidualPatch {
    fn valid(&self) -> bool {
        let expected = self.width.saturating_mul(self.height).saturating_mul(4);
        self.under.len() == expected && self.uploaded.len() == expected
    }

    fn backdrop_at(&self, x: i64, y: i64) -> Option<&[u8]> {
        let x = offset_i64(x - i64::from(self.x), 0, self.width)?;
        let y = offset_i64(y - i64::from(self.y), 0, self.height)?;
        if !self.valid() {
            return None;
        }
        let start = (y * self.width + x) * 4;
        Some(&self.under[start..start + 3])
    }
}

/// What the overlay owner reported after hiding.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HiddenOverlay {
    /// Whether any overlay pixel was on screen before the hide.
    pub was_shown: bool,
    /// Whether a compositing manager blends the overlay (no residual check is
    /// possible or needed: the compositor repaints from window buffers).
    pub composited: bool,
    /// Painted rects that may still hold our pixels, newest first.
    pub residual: Vec<ResidualPatch>,
}

/// The owner thread's answer to a hold request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HoldAnswer {
    Hidden(HiddenOverlay),
    Failed(String),
}

#[derive(Default)]
struct HoldState {
    generation: u64,
    requested: bool,
    answer: Option<(u64, HoldAnswer)>,
}

/// Handshake between a capture thread and the overlay owner thread.
pub struct CaptureHold {
    state: Mutex<HoldState>,
    changed: Condvar,
}

impl CaptureHold {
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(HoldState {
                generation: 0,
                requested: false,
                answer: None,
            }),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HoldState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Capture side: ask the owner to hide. Returns the request generation.
    pub fn request(&self) -> u64 {
        let mut state = self.lock();
        state.generation = state.generation.wrapping_add(1);
        state.requested = true;
        state.answer = None;
        state.generation
    }

    /// Capture side: wait for the owner's answer to `generation`.
    pub fn wait_answer(&self, generation: u64, timeout: Duration) -> Option<HoldAnswer> {
        let state = self.lock();
        let (mut state, _) = self
            .changed
            .wait_timeout_while(
                state,
                timeout,
                |state| !matches!(&state.answer, Some((answered, _)) if *answered == generation),
            )
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match state.answer.take() {
            Some((answered, answer)) if answered == generation => Some(answer),
            other => {
                state.answer = other;
                None
            }
        }
    }

    /// Capture side: let the overlay paint again.
    pub fn release(&self) {
        let mut state = self.lock();
        state.requested = false;
        state.answer = None;
        self.changed.notify_all();
    }

    /// Owner side: the request still waiting for an answer, if any.
    pub fn unanswered_request(&self) -> Option<u64> {
        let state = self.lock();
        (state.requested && state.answer.is_none()).then_some(state.generation)
    }

    /// Owner side: whether painting is still held.
    pub fn is_requested(&self) -> bool {
        self.lock().requested
    }

    /// Owner side: answer `generation`. A stale answer (the capture already
    /// gave up and released, or asked again) is dropped.
    pub fn answer(&self, generation: u64, answer: HoldAnswer) {
        let mut state = self.lock();
        if state.requested && state.generation == generation {
            state.answer = Some((generation, answer));
            self.changed.notify_all();
        }
    }
}

impl Default for CaptureHold {
    fn default() -> Self {
        Self::new()
    }
}

/// The process-wide hold shared by desktop and X11 window captures and the X11 overlay owner.
pub static CAPTURE_HOLD: CaptureHold = CaptureHold::new();

/// Replace overlay pixels still present in `rgba` (row-major RGBA of the whole
/// root, `width * height * 4`) with the desktop recorded under them.
///
/// A patch only speaks for pixels it actually painted (`uploaded != under`).
/// The newest paint must match the capture exactly. A match can still be
/// ambiguous when the application repainted its original background in a
/// colour the cursor also uses. Keep the live pixel if an earlier backdrop
/// at that position corroborates it. Unpainted pixels fall through.
///
/// Returns how many pixels were replaced.
pub fn scrub_residual_overlay(
    rgba: &mut [u8],
    width: usize,
    height: usize,
    patches: &[ResidualPatch],
) -> usize {
    scrub_residual_overlay_region(rgba, 0, 0, width, height, patches)
}

/// Like [`scrub_residual_overlay`], for a sub-rectangle whose top-left corner
/// is `(origin_x, origin_y)` in root-window coordinates (such as a window or
/// root-region screenshot).
pub fn scrub_residual_overlay_region(
    rgba: &mut [u8],
    origin_x: i32,
    origin_y: i32,
    width: usize,
    height: usize,
    patches: &[ResidualPatch],
) -> usize {
    if rgba.len() != width.saturating_mul(height).saturating_mul(4) {
        return 0;
    }
    let mut decided = vec![false; width * height];
    let mut replaced = 0;
    for (i, patch) in patches.iter().enumerate() {
        if !patch.valid() {
            continue;
        }
        let local_x = i64::from(patch.x) - i64::from(origin_x);
        let local_y = i64::from(patch.y) - i64::from(origin_y);
        for row in 0..patch.height {
            let Some(y) = offset_i64(local_y, row, height) else {
                continue;
            };
            for column in 0..patch.width {
                let Some(x) = offset_i64(local_x, column, width) else {
                    continue;
                };
                let source = (row * patch.width + column) * 4;
                let uploaded = &patch.uploaded[source..source + 3];
                let under = &patch.under[source..source + 3];
                if uploaded == under {
                    continue;
                }
                let index = y * width + x;
                if decided[index] {
                    continue;
                }
                decided[index] = true;
                let target = index * 4;
                let captured = &rgba[target..target + 3];
                // BGRX patch vs RGBA capture.
                if captured[0] == uploaded[2]
                    && captured[1] == uploaded[1]
                    && captured[2] == uploaded[0]
                {
                    let root_x = i64::from(patch.x) + column as i64;
                    let root_y = i64::from(patch.y) + row as i64;
                    if patches[i + 1..]
                        .iter()
                        .any(|old| old.backdrop_at(root_x, root_y) == Some(uploaded))
                    {
                        continue;
                    }
                    rgba[target] = under[2];
                    rgba[target + 1] = under[1];
                    rgba[target + 2] = under[0];
                    replaced += 1;
                }
            }
        }
    }
    replaced
}

fn offset_i64(origin: i64, delta: usize, limit: usize) -> Option<usize> {
    let value = origin.checked_add(i64::try_from(delta).ok()?)?;
    usize::try_from(value).ok().filter(|value| *value < limit)
}

/// Excluder used by Linux desktop and X11 window captures.
pub struct OverlayExcluder;

impl OverlayCaptureExcluder for OverlayExcluder {
    type Hidden = HiddenOverlay;

    fn exclude(&self) -> ExclusionStart<HiddenOverlay> {
        if let Some(reason) = crate::overlay::wayland_capture_limitation() {
            return ExclusionStart::Unsupported { reason };
        }
        if !crate::overlay::x11_overlay_live() {
            return ExclusionStart::NotPresent;
        }
        exclude_with_hold(
            &CAPTURE_HOLD,
            crate::overlay::wake_x11_overlay,
            HOLD_ACK_TIMEOUT,
            HIDE_SETTLE,
        )
    }

    fn restore(&self, _hidden: HiddenOverlay) {
        release_hold();
    }
}

fn exclude_with_hold(
    hold: &CaptureHold,
    mut wake: impl FnMut(),
    timeout: Duration,
    settle: Duration,
) -> ExclusionStart<HiddenOverlay> {
    let generation = hold.request();
    wake();
    match hold.wait_answer(generation, timeout) {
        Some(HoldAnswer::Hidden(hidden)) => {
            if hidden.was_shown && !settle.is_zero() {
                std::thread::sleep(settle);
            }
            ExclusionStart::Excluded {
                method: if hidden.composited {
                    X11_COMPOSITED_METHOD
                } else {
                    X11_METHOD
                },
                hidden,
            }
        }
        Some(HoldAnswer::Failed(error)) => {
            hold.release();
            wake();
            ExclusionStart::Unsupported {
                reason: format!("the X11 agent cursor overlay could not be hidden: {error}"),
            }
        }
        None => {
            hold.release();
            wake();
            ExclusionStart::Unsupported {
                reason: format!(
                    "the X11 agent cursor overlay did not hide within {} ms",
                    timeout.as_millis()
                ),
            }
        }
    }
}

fn release_hold() {
    CAPTURE_HOLD.release();
    crate::overlay::wake_x11_overlay();
}

/// Outcome reported when a redirected X11 window is captured directly from its
/// own Composite backing pixmap instead of the shared on-screen framebuffer.
pub fn offscreen_window_capture_report_for(overlay_live: bool) -> AgentOverlayCapture {
    if overlay_live {
        AgentOverlayCapture::excluded(X11_COMPOSITE_PIXMAP_METHOD)
    } else {
        AgentOverlayCapture::not_present()
    }
}

/// Run an X11 window capture with overlay exclusion: prefer `offscreen` when
/// the window has a redirected Composite backing pixmap; otherwise acquire
/// `excluder`, resolve the window's root-relative origin inside the hold only
/// when residual patches exist (so it is never stale across the wait/settle),
/// capture, and verify or scrub the pixels.
pub(crate) fn capture_window_excluding_overlay<X, E>(
    excluder: &X,
    overlay_live: bool,
    offscreen: impl FnOnce() -> Option<CapturedImage>,
    resolve_origin: impl FnOnce() -> Option<(i32, i32)>,
    capture: impl FnOnce() -> Result<CapturedImage, E>,
    verify: impl FnOnce(
        CapturedImage,
        Option<(i32, i32)>,
        Option<&HiddenOverlay>,
    ) -> (CapturedImage, ResidualCheck),
) -> Result<(CapturedImage, AgentOverlayCapture), E>
where
    X: OverlayCaptureExcluder<Hidden = HiddenOverlay>,
{
    if let Some(image) = offscreen() {
        return Ok((image, offscreen_window_capture_report_for(overlay_live)));
    }
    capture_excluding_overlays(excluder, |hidden| {
        let origin = if hidden.is_some_and(|h| !h.residual.is_empty()) {
            resolve_origin()
        } else {
            None
        };
        let image = capture()?;
        Ok(verify(image, origin, hidden))
    })
}

/// Record `report` in a `get_window_state` structured payload and return a
/// plain-text caveat whenever Driver-owned overlay pixels may still appear in
/// the screenshot.
pub fn publish_window_overlay_report(
    structured: &mut serde_json::Value,
    report: &AgentOverlayCapture,
) -> Option<String> {
    structured["agent_overlay_capture"] = serde_json::json!(report);
    let mut note = String::new();
    cursor_overlay::capture_exclusion::append_summary_note(&mut note, report);
    let trimmed = note.trim_start_matches("; ");
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Inspect a PNG captured while the overlay was hidden, scrubbing any pixels
/// the overlay's last frame left behind. Returns the (possibly re-encoded) PNG
/// and the verdict.
#[cfg(target_os = "linux")]
pub fn verify_hidden_capture(
    png: Vec<u8>,
    hidden: Option<&HiddenOverlay>,
) -> (Vec<u8>, ResidualCheck) {
    let Some(hidden) = hidden.filter(|hidden| !hidden.residual.is_empty()) else {
        return (png, ResidualCheck::Clean);
    };
    let decoded = match image::load_from_memory(&png) {
        Ok(decoded) => decoded.to_rgba8(),
        Err(error) => {
            return (
                png,
                ResidualCheck::Residual {
                    reason: format!(
                        "the desktop capture could not be checked for leftover overlay pixels: \
                         {error}"
                    ),
                },
            )
        }
    };
    let (width, height) = decoded.dimensions();
    let mut rgba = decoded.into_raw();
    let replaced =
        scrub_residual_overlay(&mut rgba, width as usize, height as usize, &hidden.residual);
    if replaced == 0 {
        return (png, ResidualCheck::Clean);
    }
    match cua_driver_core::image_utils::encode_rgba_to_png(&rgba, width, height) {
        Ok(repaired) => (
            repaired,
            ResidualCheck::Repaired {
                method: X11_SAVE_UNDER_REPAIR,
            },
        ),
        Err(error) => (
            png,
            ResidualCheck::Residual {
                reason: format!(
                    "{replaced} leftover overlay pixels were found but the repaired capture \
                     could not be encoded: {error}"
                ),
            },
        ),
    }
}

/// Scrub leftover non-composited overlay pixels from a captured RGBA buffer
/// whose top-left corner sits at `(origin_x, origin_y)` on root, returning the
/// honest [`ResidualCheck`] verdict.
pub fn verify_hidden_rgba_region(
    rgba: &mut [u8],
    origin_x: i32,
    origin_y: i32,
    width: usize,
    height: usize,
    hidden: Option<&HiddenOverlay>,
) -> ResidualCheck {
    let Some(hidden) = hidden.filter(|hidden| !hidden.residual.is_empty()) else {
        return ResidualCheck::Clean;
    };
    let expected = width.saturating_mul(height).saturating_mul(4);
    if rgba.len() != expected {
        return ResidualCheck::Residual {
            reason: format!(
                "the window capture buffer length ({}) did not match {width}x{height} RGBA, so \
                 leftover overlay pixels could not be checked",
                rgba.len()
            ),
        };
    }
    if scrub_residual_overlay_region(rgba, origin_x, origin_y, width, height, &hidden.residual) > 0
    {
        ResidualCheck::Repaired {
            method: X11_SAVE_UNDER_REPAIR,
        }
    } else {
        ResidualCheck::Clean
    }
}

/// Inspect a captured window or region image whose top-left corner sits at
/// `origin` on root, scrubbing any pixels the overlay's last frame left behind
/// and reporting the resulting [`ResidualCheck`]. When residual patches exist
/// but `origin` is unknown, or when a PNG cannot be decoded or re-encoded,
/// returns [`ResidualCheck::Residual`] instead of claiming the capture is clean.
pub(crate) fn verify_hidden_image_region_with(
    image: CapturedImage,
    origin: Option<(i32, i32)>,
    hidden: Option<&HiddenOverlay>,
    decode_png: impl FnOnce(&[u8]) -> Result<RgbaFrame, String>,
    encode_png: impl FnOnce(&[u8], u32, u32) -> Result<Vec<u8>, String>,
) -> (CapturedImage, ResidualCheck) {
    let Some(hidden_overlay) = hidden.filter(|hidden| !hidden.residual.is_empty()) else {
        return (image, ResidualCheck::Clean);
    };
    let Some((origin_x, origin_y)) = origin else {
        return (
            image,
            ResidualCheck::Residual {
                reason: "the window's root-relative origin was unavailable, so leftover overlay \
                         pixels could not be checked"
                    .into(),
            },
        );
    };
    match image {
        CapturedImage::Rgba(mut frame) => {
            let check = verify_hidden_rgba_region(
                &mut frame.rgba,
                origin_x,
                origin_y,
                frame.width as usize,
                frame.height as usize,
                Some(hidden_overlay),
            );
            (CapturedImage::Rgba(frame), check)
        }
        CapturedImage::Png(png) => {
            let mut decoded = match decode_png(&png) {
                Ok(decoded) => decoded,
                Err(error) => {
                    return (
                        CapturedImage::Png(png),
                        ResidualCheck::Residual {
                            reason: format!(
                                "the window capture could not be checked for leftover overlay \
                                 pixels: {error}"
                            ),
                        },
                    );
                }
            };
            let width = decoded.width as usize;
            let height = decoded.height as usize;
            let expected = width.saturating_mul(height).saturating_mul(4);
            if decoded.rgba.len() != expected {
                return (
                    CapturedImage::Png(png),
                    ResidualCheck::Residual {
                        reason: format!(
                            "the decoded window capture buffer length ({}) did not match \
                             {width}x{height} RGBA, so leftover overlay pixels could not be checked",
                            decoded.rgba.len()
                        ),
                    },
                );
            }
            let replaced = scrub_residual_overlay_region(
                &mut decoded.rgba,
                origin_x,
                origin_y,
                width,
                height,
                &hidden_overlay.residual,
            );
            if replaced == 0 {
                return (CapturedImage::Png(png), ResidualCheck::Clean);
            }
            match encode_png(&decoded.rgba, decoded.width, decoded.height) {
                Ok(repaired) => (
                    CapturedImage::Png(repaired),
                    ResidualCheck::Repaired {
                        method: X11_SAVE_UNDER_REPAIR,
                    },
                ),
                Err(error) => (
                    CapturedImage::Png(png),
                    ResidualCheck::Residual {
                        reason: format!(
                            "{replaced} leftover overlay pixels were found but the repaired \
                             window capture could not be encoded: {error}"
                        ),
                    },
                ),
            }
        }
    }
}

/// Inspect a captured window or region image whose top-left corner sits at
/// `origin` on root, scrubbing any leftover non-composited overlay pixels and
/// returning the (possibly re-encoded) image alongside its [`ResidualCheck`].
#[cfg(target_os = "linux")]
pub fn verify_hidden_image_region(
    image: CapturedImage,
    origin: Option<(i32, i32)>,
    hidden: Option<&HiddenOverlay>,
) -> (CapturedImage, ResidualCheck) {
    verify_hidden_image_region_with(
        image,
        origin,
        hidden,
        |png| {
            let decoded = image::load_from_memory(png)
                .map_err(|error| error.to_string())?
                .to_rgba8();
            let (width, height) = decoded.dimensions();
            Ok(RgbaFrame {
                width,
                height,
                rgba: decoded.into_raw(),
            })
        },
        |rgba, width, height| {
            cua_driver_core::image_utils::encode_rgba_to_png(rgba, width, height)
                .map_err(|error| error.to_string())
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bgrx(pixels: &[[u8; 3]]) -> Vec<u8> {
        pixels
            .iter()
            .flat_map(|[r, g, b]| [*b, *g, *r, 0])
            .collect()
    }

    fn rgba(pixels: &[[u8; 3]]) -> Vec<u8> {
        pixels
            .iter()
            .flat_map(|[r, g, b]| [*r, *g, *b, 255])
            .collect()
    }

    const DESK: [u8; 3] = [200, 200, 200];
    const CURSOR: [u8; 3] = [120, 60, 220];
    const REPAINTED: [u8; 3] = [10, 120, 10];

    #[test]
    fn leftover_overlay_pixels_are_replaced_with_the_recorded_desktop() {
        // 3x1 screen; the patch painted the middle pixel.
        let mut capture = rgba(&[DESK, CURSOR, DESK]);
        let patch = ResidualPatch {
            x: 0,
            y: 0,
            width: 3,
            height: 1,
            under: bgrx(&[DESK, DESK, DESK]),
            uploaded: bgrx(&[DESK, CURSOR, DESK]),
        };
        assert_eq!(scrub_residual_overlay(&mut capture, 3, 1, &[patch]), 1);
        assert_eq!(capture, rgba(&[DESK, DESK, DESK]));
    }

    #[test]
    fn a_repainted_pixel_is_kept() {
        let mut capture = rgba(&[REPAINTED]);
        let patch = ResidualPatch {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            under: bgrx(&[DESK]),
            uploaded: bgrx(&[CURSOR]),
        };
        assert_eq!(scrub_residual_overlay(&mut capture, 1, 1, &[patch]), 0);
        assert_eq!(capture, rgba(&[REPAINTED]));
    }

    #[test]
    fn the_newest_painting_patch_decides_and_unpainted_pixels_fall_through() {
        // Newest patch painted pixel 0 only; pixel 1 is a backdrop copy there
        // (uploaded == under), so the older patch that painted pixel 1 speaks.
        let newest = ResidualPatch {
            x: 0,
            y: 0,
            width: 2,
            height: 1,
            under: bgrx(&[DESK, DESK]),
            uploaded: bgrx(&[CURSOR, DESK]),
        };
        let older = ResidualPatch {
            x: 0,
            y: 0,
            width: 2,
            height: 1,
            under: bgrx(&[DESK, DESK]),
            uploaded: bgrx(&[REPAINTED, CURSOR]),
        };
        // Pixel 0 shows the older frame's paint, which the newest frame
        // painted over: after the hide the window must have repainted it.
        let mut capture = rgba(&[REPAINTED, CURSOR]);
        assert_eq!(
            scrub_residual_overlay(&mut capture, 2, 1, &[newest, older]),
            1
        );
        assert_eq!(capture, rgba(&[REPAINTED, DESK]));
    }

    #[test]
    fn an_earlier_backdrop_distinguishes_a_repaint_from_nearby_residue() {
        // The cursor colour also occurs in the application. After the
        // expose only the first pixel is back to the original backdrop.
        let older = ResidualPatch {
            x: 51,
            y: 80,
            width: 2,
            height: 1,
            under: bgrx(&[CURSOR, DESK]),
            uploaded: bgrx(&[REPAINTED, REPAINTED]),
        };
        let recent = ResidualPatch {
            x: 50,
            y: 80,
            width: 3,
            height: 1,
            under: bgrx(&[DESK, REPAINTED, DESK]),
            uploaded: bgrx(&[DESK, CURSOR, CURSOR]),
        };
        let mut capture = rgba(&[CURSOR, CURSOR]);
        assert_eq!(
            scrub_residual_overlay_region(&mut capture, 51, 80, 2, 1, &[recent, older]),
            1
        );
        assert_eq!(capture, rgba(&[CURSOR, DESK]));
    }

    #[test]
    fn patches_are_clipped_to_the_screen() {
        let mut capture = rgba(&[CURSOR, DESK]);
        let patch = ResidualPatch {
            x: -1,
            y: 0,
            width: 2,
            height: 2,
            under: bgrx(&[DESK, DESK, DESK, DESK]),
            uploaded: bgrx(&[CURSOR, CURSOR, CURSOR, CURSOR]),
        };
        assert_eq!(scrub_residual_overlay(&mut capture, 2, 1, &[patch]), 1);
        assert_eq!(capture, rgba(&[DESK, DESK]));
    }

    #[test]
    fn malformed_inputs_change_nothing() {
        let mut capture = rgba(&[CURSOR]);
        let short = ResidualPatch {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            under: vec![0; 3],
            uploaded: bgrx(&[CURSOR]),
        };
        assert_eq!(scrub_residual_overlay(&mut capture, 1, 1, &[short]), 0);
        assert_eq!(scrub_residual_overlay(&mut capture, 2, 2, &[]), 0);
        assert_eq!(capture, rgba(&[CURSOR]));
    }

    #[test]
    fn hold_answers_reach_only_the_current_request() {
        let hold = CaptureHold::new();
        assert_eq!(hold.unanswered_request(), None);
        let first = hold.request();
        assert_eq!(hold.unanswered_request(), Some(first));
        assert!(hold.is_requested());
        hold.answer(first, HoldAnswer::Hidden(HiddenOverlay::default()));
        assert_eq!(hold.unanswered_request(), None);
        assert_eq!(
            hold.wait_answer(first, Duration::ZERO),
            Some(HoldAnswer::Hidden(HiddenOverlay::default()))
        );
        hold.release();
        assert!(!hold.is_requested());

        // An answer that arrives after the capture gave up is dropped.
        let second = hold.request();
        hold.release();
        hold.answer(second, HoldAnswer::Failed("late".into()));
        assert_eq!(hold.wait_answer(second, Duration::ZERO), None);

        // An answer for an older request never satisfies a newer one.
        let third = hold.request();
        hold.answer(second, HoldAnswer::Failed("stale".into()));
        assert_eq!(hold.wait_answer(third, Duration::ZERO), None);
        assert_eq!(hold.unanswered_request(), Some(third));
    }

    #[test]
    fn scrub_residual_overlay_region_applies_window_origin_offset() {
        let mut capture = rgba(&[DESK, CURSOR, DESK, DESK]);
        let patch = ResidualPatch {
            x: 101,
            y: 200,
            width: 1,
            height: 1,
            under: bgrx(&[DESK]),
            uploaded: bgrx(&[CURSOR]),
        };
        assert_eq!(
            scrub_residual_overlay_region(&mut capture, 100, 200, 2, 2, &[patch]),
            1
        );
        assert_eq!(capture, rgba(&[DESK, DESK, DESK, DESK]));
    }

    #[test]
    fn hold_wait_wakes_when_the_owner_answers_from_another_thread() {
        let hold = std::sync::Arc::new(CaptureHold::new());
        let generation = hold.request();
        let owner = {
            let hold = std::sync::Arc::clone(&hold);
            std::thread::spawn(move || {
                while hold.unanswered_request().is_none() {
                    std::thread::yield_now();
                }
                hold.answer(generation, HoldAnswer::Failed("owner".into()));
            })
        };
        assert_eq!(
            hold.wait_answer(generation, Duration::from_secs(5)),
            Some(HoldAnswer::Failed("owner".into()))
        );
        owner.join().unwrap();
    }

    struct HoldExcluder {
        hold: std::sync::Arc<CaptureHold>,
        wakes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        live: bool,
        timeout: Duration,
    }

    impl OverlayCaptureExcluder for HoldExcluder {
        type Hidden = HiddenOverlay;

        fn exclude(&self) -> ExclusionStart<HiddenOverlay> {
            if !self.live {
                return ExclusionStart::NotPresent;
            }
            exclude_with_hold(
                &self.hold,
                || {
                    self.wakes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                },
                self.timeout,
                Duration::ZERO,
            )
        }

        fn restore(&self, _hidden: HiddenOverlay) {
            self.hold.release();
            self.wakes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn spawn_single_answer(
        hold: &std::sync::Arc<CaptureHold>,
        answer: HoldAnswer,
    ) -> std::thread::JoinHandle<()> {
        let hold = std::sync::Arc::clone(hold);
        std::thread::spawn(move || {
            let generation = loop {
                if let Some(generation) = hold.unanswered_request() {
                    break generation;
                }
                std::thread::yield_now();
            };
            hold.answer(generation, answer);
        })
    }

    fn sample_patch(x: i32, y: i32) -> ResidualPatch {
        ResidualPatch {
            x,
            y,
            width: 1,
            height: 1,
            under: bgrx(&[DESK]),
            uploaded: bgrx(&[CURSOR]),
        }
    }

    #[test]
    fn offscreen_window_capture_skips_hold_and_reports_presence() {
        let hold = std::sync::Arc::new(CaptureHold::new());
        let wakes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let excluder = HoldExcluder {
            hold: std::sync::Arc::clone(&hold),
            wakes: std::sync::Arc::clone(&wakes),
            live: true,
            timeout: Duration::from_secs(1),
        };
        let expected = CapturedImage::Png(vec![0x89, b'P', b'N', b'G']);

        let (img, report) = capture_window_excluding_overlay::<_, &str>(
            &excluder,
            true,
            || Some(expected.clone()),
            || panic!("offscreen capture must not resolve origin"),
            || panic!("offscreen capture must not invoke on-screen backend"),
            |_, _, _| panic!("offscreen capture must not scrub"),
        )
        .unwrap();
        assert_eq!(img, expected);
        assert_eq!(
            report,
            AgentOverlayCapture::excluded(X11_COMPOSITE_PIXMAP_METHOD)
        );
        assert_eq!(wakes.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!hold.is_requested());

        let (_, report_absent) = capture_window_excluding_overlay::<_, &str>(
            &excluder,
            false,
            || Some(expected),
            || panic!("offscreen capture must not resolve origin"),
            || panic!("offscreen capture must not invoke on-screen backend"),
            |_, _, _| panic!("offscreen capture must not scrub"),
        )
        .unwrap();
        assert_eq!(report_absent, AgentOverlayCapture::not_present());
    }

    #[test]
    fn window_capture_resolves_origin_inside_hold_scrubs_and_reports_repair() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let hold = std::sync::Arc::new(CaptureHold::new());
        let wakes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let owner = spawn_single_answer(
            &hold,
            HoldAnswer::Hidden(HiddenOverlay {
                was_shown: true,
                composited: false,
                residual: vec![sample_patch(101, 200)],
            }),
        );
        let excluder = HoldExcluder {
            hold: std::sync::Arc::clone(&hold),
            wakes: std::sync::Arc::clone(&wakes),
            live: true,
            timeout: Duration::from_secs(5),
        };
        let origin_resolved_while_held = AtomicBool::new(false);
        let captured_while_held = AtomicBool::new(false);

        let (image, report) = capture_window_excluding_overlay::<_, &str>(
            &excluder,
            true,
            || None,
            || {
                origin_resolved_while_held.store(hold.is_requested(), Ordering::SeqCst);
                Some((100, 200))
            },
            || {
                captured_while_held.store(hold.is_requested(), Ordering::SeqCst);
                Ok(CapturedImage::Rgba(RgbaFrame {
                    width: 2,
                    height: 1,
                    rgba: rgba(&[DESK, CURSOR]),
                }))
            },
            |image, origin, hidden| {
                verify_hidden_image_region_with(
                    image,
                    origin,
                    hidden,
                    |_| unreachable!(),
                    |_, _, _| unreachable!(),
                )
            },
        )
        .unwrap();
        owner.join().unwrap();

        assert!(origin_resolved_while_held.load(Ordering::SeqCst));
        assert!(captured_while_held.load(Ordering::SeqCst));
        assert!(!hold.is_requested(), "hold must be released after capture");
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
        assert_eq!(
            image,
            CapturedImage::Rgba(RgbaFrame {
                width: 2,
                height: 1,
                rgba: rgba(&[DESK, DESK]),
            })
        );
        assert_eq!(
            report,
            AgentOverlayCapture::excluded(format!("{X11_METHOD}+{X11_SAVE_UNDER_REPAIR}"))
        );
    }

    #[test]
    fn window_capture_releases_hold_on_error_and_panic() {
        use std::sync::atomic::Ordering;

        let hold = std::sync::Arc::new(CaptureHold::new());
        let wakes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let owner = spawn_single_answer(
            &hold,
            HoldAnswer::Hidden(HiddenOverlay {
                was_shown: true,
                composited: true,
                residual: Vec::new(),
            }),
        );
        let excluder = HoldExcluder {
            hold: std::sync::Arc::clone(&hold),
            wakes: std::sync::Arc::clone(&wakes),
            live: true,
            timeout: Duration::from_secs(5),
        };
        let err = capture_window_excluding_overlay::<_, &str>(
            &excluder,
            true,
            || None,
            || panic!("origin must not be queried when residual is empty"),
            || Err("xshm failed"),
            |_, _, _| unreachable!(),
        )
        .unwrap_err();
        owner.join().unwrap();
        assert_eq!(err, "xshm failed");
        assert!(!hold.is_requested());
        assert_eq!(wakes.load(Ordering::SeqCst), 2);

        let owner = spawn_single_answer(
            &hold,
            HoldAnswer::Hidden(HiddenOverlay {
                was_shown: true,
                composited: false,
                residual: Vec::new(),
            }),
        );
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = capture_window_excluding_overlay::<_, &str>(
                &excluder,
                true,
                || None,
                || None,
                || panic!("backend panic"),
                |_, _, _| unreachable!(),
            );
        }));
        owner.join().unwrap();
        assert!(panicked.is_err());
        assert!(!hold.is_requested());
        assert_eq!(wakes.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn window_capture_reports_composited_absent_failed_and_timeout_holds() {
        use std::sync::atomic::Ordering;

        let hold = std::sync::Arc::new(CaptureHold::new());
        let wakes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let owner = spawn_single_answer(
            &hold,
            HoldAnswer::Hidden(HiddenOverlay {
                was_shown: true,
                composited: true,
                residual: Vec::new(),
            }),
        );
        let excluder = HoldExcluder {
            hold: std::sync::Arc::clone(&hold),
            wakes: std::sync::Arc::clone(&wakes),
            live: true,
            timeout: Duration::from_secs(5),
        };
        let frame = || {
            Ok::<_, &str>(CapturedImage::Rgba(RgbaFrame {
                width: 1,
                height: 1,
                rgba: rgba(&[DESK]),
            }))
        };
        let (_, report) = capture_window_excluding_overlay(
            &excluder,
            true,
            || None,
            || panic!("composited hold has no residual patches"),
            frame,
            |img, _, _| (img, ResidualCheck::Clean),
        )
        .unwrap();
        owner.join().unwrap();
        assert_eq!(report, AgentOverlayCapture::excluded(X11_COMPOSITED_METHOD));

        let owner = spawn_single_answer(&hold, HoldAnswer::Failed("x11 lost".into()));
        let (_, failed_report) = capture_window_excluding_overlay(
            &excluder,
            true,
            || None,
            || None,
            frame,
            |img, _, _| (img, ResidualCheck::Clean),
        )
        .unwrap();
        owner.join().unwrap();
        assert!(!hold.is_requested());
        assert!(!failed_report.is_clean());
        assert!(
            failed_report
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("x11 lost")),
            "{failed_report:?}"
        );

        let timeout_excluder = HoldExcluder {
            hold: std::sync::Arc::clone(&hold),
            wakes: std::sync::Arc::clone(&wakes),
            live: true,
            timeout: Duration::from_millis(5),
        };
        let (_, timeout_report) = capture_window_excluding_overlay(
            &timeout_excluder,
            true,
            || None,
            || None,
            frame,
            |img, _, _| (img, ResidualCheck::Clean),
        )
        .unwrap();
        assert!(!hold.is_requested());
        assert!(!timeout_report.is_clean());
        assert!(
            timeout_report
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("5 ms")),
            "{timeout_report:?}"
        );

        let before = wakes.load(Ordering::SeqCst);
        let absent_excluder = HoldExcluder {
            hold,
            wakes: std::sync::Arc::clone(&wakes),
            live: false,
            timeout: Duration::from_secs(1),
        };
        let (_, absent_report) = capture_window_excluding_overlay(
            &absent_excluder,
            false,
            || None,
            || None,
            frame,
            |img, _, _| (img, ResidualCheck::Clean),
        )
        .unwrap();
        assert_eq!(absent_report, AgentOverlayCapture::not_present());
        assert_eq!(wakes.load(Ordering::SeqCst), before);
    }

    #[test]
    fn verify_hidden_image_region_reports_missing_origin_and_png_codec_errors() {
        let hidden = HiddenOverlay {
            was_shown: true,
            composited: false,
            residual: vec![sample_patch(10, 20)],
        };
        let raw_png = vec![1, 2, 3, 4];

        // No residual patches: clean even without an origin.
        let (_, clean_no_residual) = verify_hidden_image_region_with(
            CapturedImage::Png(raw_png.clone()),
            None,
            None,
            |_| panic!("decode must not run without residual patches"),
            |_, _, _| unreachable!(),
        );
        assert_eq!(clean_no_residual, ResidualCheck::Clean);

        // Residual patches present, origin missing: never claim clean.
        let (_, missing_origin) = verify_hidden_image_region_with(
            CapturedImage::Png(raw_png.clone()),
            None,
            Some(&hidden),
            |_| panic!("decode must not run without an origin"),
            |_, _, _| unreachable!(),
        );
        assert!(matches!(missing_origin, ResidualCheck::Residual { .. }));

        // Mismatched RGBA buffer length: never claim clean.
        let (_, bad_len) = verify_hidden_image_region_with(
            CapturedImage::Rgba(RgbaFrame {
                width: 2,
                height: 2,
                rgba: vec![0; 4],
            }),
            Some((10, 20)),
            Some(&hidden),
            |_| unreachable!(),
            |_, _, _| unreachable!(),
        );
        assert!(matches!(bad_len, ResidualCheck::Residual { .. }));

        // PNG decode failure keeps original bytes and reports residual.
        let (kept, decode_err) = verify_hidden_image_region_with(
            CapturedImage::Png(raw_png.clone()),
            Some((10, 20)),
            Some(&hidden),
            |_| Err("corrupt png".into()),
            |_, _, _| unreachable!(),
        );
        assert_eq!(kept, CapturedImage::Png(raw_png.clone()));
        assert!(matches!(
            decode_err,
            ResidualCheck::Residual { ref reason } if reason.contains("corrupt png")
        ));

        // PNG with already-repainted pixel stays clean without re-encoding.
        let (untouched, repainted_check) = verify_hidden_image_region_with(
            CapturedImage::Png(raw_png.clone()),
            Some((10, 20)),
            Some(&hidden),
            |_| {
                Ok(RgbaFrame {
                    width: 1,
                    height: 1,
                    rgba: rgba(&[REPAINTED]),
                })
            },
            |_, _, _| panic!("clean PNG must not be re-encoded"),
        );
        assert_eq!(untouched, CapturedImage::Png(raw_png.clone()));
        assert_eq!(repainted_check, ResidualCheck::Clean);

        // PNG with leftover overlay pixel is scrubbed and re-encoded.
        let (repaired, repaired_check) = verify_hidden_image_region_with(
            CapturedImage::Png(raw_png.clone()),
            Some((10, 20)),
            Some(&hidden),
            |_| {
                Ok(RgbaFrame {
                    width: 1,
                    height: 1,
                    rgba: rgba(&[CURSOR]),
                })
            },
            |pixels, w, h| {
                assert_eq!((w, h), (1, 1));
                assert_eq!(pixels, rgba(&[DESK]));
                Ok(vec![9, 9, 9])
            },
        );
        assert_eq!(repaired, CapturedImage::Png(vec![9, 9, 9]));
        assert_eq!(
            repaired_check,
            ResidualCheck::Repaired {
                method: X11_SAVE_UNDER_REPAIR,
            }
        );

        // PNG re-encode failure preserves original bytes and reports residual.
        let (kept_after_encode_err, encode_err) = verify_hidden_image_region_with(
            CapturedImage::Png(raw_png.clone()),
            Some((10, 20)),
            Some(&hidden),
            |_| {
                Ok(RgbaFrame {
                    width: 1,
                    height: 1,
                    rgba: rgba(&[CURSOR]),
                })
            },
            |_, _, _| Err("encoder full".into()),
        );
        assert_eq!(kept_after_encode_err, CapturedImage::Png(raw_png));
        assert!(matches!(
            encode_err,
            ResidualCheck::Residual { ref reason }
                if reason.contains("1 leftover overlay pixels") && reason.contains("encoder full")
        ));
    }

    #[test]
    fn publish_window_overlay_report_emits_schema_valid_payload_and_caveat() {
        use cua_driver_contract::{ToolOutput, WindowStateOutput};

        let mut clean = serde_json::json!({
            "pid": 42,
            "window_id": 7,
            "screenshot_width": 320,
            "screenshot_height": 200,
            "screenshot_mime_type": "image/png",
        });
        assert_eq!(
            publish_window_overlay_report(&mut clean, &AgentOverlayCapture::not_present()),
            None
        );
        assert_eq!(
            clean["agent_overlay_capture"],
            serde_json::json!({"status": "not_present"})
        );
        assert_eq!(
            publish_window_overlay_report(&mut clean, &AgentOverlayCapture::excluded(X11_METHOD)),
            None
        );
        assert_eq!(
            clean["agent_overlay_capture"],
            serde_json::json!({"status": "excluded", "method": X11_METHOD})
        );
        let parsed: WindowStateOutput = serde_json::from_value(clean).unwrap();
        parsed.validate().unwrap();

        let mut unexcluded = serde_json::json!({
            "pid": 42,
            "window_id": 7,
            "screenshot_width": 320,
            "screenshot_height": 200,
            "screenshot_mime_type": "image/png",
        });
        let note = publish_window_overlay_report(
            &mut unexcluded,
            &AgentOverlayCapture::not_excluded("overlay timed out"),
        )
        .expect("not_excluded must emit a caveat");
        assert!(!note.starts_with(';'), "{note}");
        assert!(note.contains("agent cursor overlay"), "{note}");
        assert!(note.contains("overlay timed out"), "{note}");
        assert_eq!(
            unexcluded["agent_overlay_capture"],
            serde_json::json!({"status": "not_excluded", "reason": "overlay timed out"})
        );
        let parsed: WindowStateOutput = serde_json::from_value(unexcluded).unwrap();
        parsed.validate().unwrap();
    }
}

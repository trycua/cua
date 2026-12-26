// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Linux adapter of `cursor_overlay::capture_exclusion`.
//!
//! Neither X11 nor Wayland can leave one client's pixels out of a screen
//! capture, so the overlay hides around it: the host takes every cursor off
//! the screen, waits until the display server has applied that, and paints
//! nothing until the capture is done.
//!
//! On X11 the pixels under a hidden window come back only when the compositing
//! manager or the window below repaints them. The adapter looks for leftover
//! cursor pixels before it reports the overlay as excluded.

use std::time::Duration;

use cursor_overlay::capture_exclusion::{
    AgentOverlayCapture, ExclusionStart, OverlayCaptureExcluder,
};
use cursor_overlay::{Concealed, OVERLAY};

/// Methods reported in `agent_overlay_capture.method`.
pub const HIDDEN_METHOD: &str = "overlay_hidden_for_capture";
pub const X11_COMPOSITE_PIXMAP_METHOD: &str = "x11_composite_name_window_pixmap";
/// KWin 6.6.1 and later leaves the caller's windows out of its captures, which
/// covers a cursor that did not hide in time.
pub const KWIN_METHOD: &str = "kwin_hide_caller_windows";

/// How long the overlay may take to hide.
const HIDE_WITHIN: Duration = Duration::from_millis(1500);
/// How long the windows below may take to repaint.
const REPAINT_WITHIN: Duration = Duration::from_millis(250);

/// Excluder used by Linux desktop and X11 window captures.
pub struct OverlayExcluder;

impl OverlayCaptureExcluder for OverlayExcluder {
    type Hidden = Concealed;

    fn exclude(&self) -> ExclusionStart<Concealed> {
        let hidden = match OVERLAY.conceal(HIDE_WITHIN) {
            Ok(hidden) if hidden.tiles.is_empty() => {
                return ExclusionStart::NotPresent { hold: Some(hidden) }
            }
            Ok(hidden) => hidden,
            Err(reason) => return ExclusionStart::Unsupported { reason, hold: None },
        };
        match wait_for_repaint(&hidden) {
            Ok(()) => ExclusionStart::Excluded {
                method: HIDDEN_METHOD,
                hidden,
            },
            Err(reason) => ExclusionStart::Unsupported {
                reason,
                hold: Some(hidden),
            },
        }
    }

    fn restore(&self, hidden: Concealed) {
        drop(hidden);
    }
}

#[cfg(target_os = "linux")]
fn wait_for_repaint(hidden: &Concealed) -> Result<(), String> {
    use crate::desktop::{desktop, Desktop};
    use std::time::Instant;
    // A Wayland compositor repaints everything itself.
    if desktop() != Desktop::X11 {
        return Ok(());
    }
    let (conn, screen) = x11rb::connect(None).map_err(|error| error.to_string())?;
    let root = x11rb::connection::Connection::setup(&conn).roots[screen].root;
    let deadline = Instant::now() + REPAINT_WITHIN;
    loop {
        let covered = hidden
            .tiles
            .iter()
            .any(|tile| still_painted(&conn, root, tile));
        if !covered {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "the window under the agent cursor did not repaint within {} ms",
                REPAINT_WITHIN.as_millis()
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(not(target_os = "linux"))]
fn wait_for_repaint(_: &Concealed) -> Result<(), String> {
    Ok(())
}

/// Whether the screen still shows `tile`'s artwork.
#[cfg(target_os = "linux")]
fn still_painted(
    conn: &impl x11rb::connection::Connection,
    root: u32,
    tile: &cursor_overlay::Tile,
) -> bool {
    use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat};
    let screen = conn
        .get_geometry(root)
        .ok()
        .and_then(|cookie| cookie.reply().ok());
    let Some(screen) = screen else { return false };
    let (x, y) = tile.origin();
    let clip = |at: i32, size: u32, limit: u16| {
        let start = at.clamp(0, i32::from(limit));
        (
            start,
            (at + size as i32).clamp(start, i32::from(limit)) - start,
        )
    };
    let (left, width) = clip(x, tile.width, screen.width);
    let (top, height) = clip(y, tile.height, screen.height);
    if width == 0 || height == 0 {
        return false;
    }
    let (at, size) = ((left as i16, top as i16), (width as u16, height as u16));
    let shown = conn
        .get_image(ImageFormat::Z_PIXMAP, root, at.0, at.1, size.0, size.1, !0)
        .ok()
        .and_then(|cookie| cookie.reply().ok());
    shown.is_some_and(|image| artwork_left(tile, (left - x, top - y), width as usize, &image.data))
}

/// Whether `bgrx`, a `width` pixel wide part of the screen that starts at
/// `inset` inside `tile`, still shows the tile's coloured pixels. White ones
/// prove nothing: most pages are white.
#[cfg(target_os = "linux")]
fn artwork_left(tile: &cursor_overlay::Tile, inset: (i32, i32), width: usize, bgrx: &[u8]) -> bool {
    let (mut coloured, mut left) = (0_usize, 0_usize);
    for (row, line) in bgrx.chunks_exact(width * 4).enumerate() {
        let start = ((inset.1 as usize + row) * tile.width as usize + inset.0 as usize) * 4;
        let Some(artwork) = tile.pixels.get(start..start + width * 4) else {
            break;
        };
        for (pixel, screen) in artwork.chunks_exact(4).zip(line.chunks_exact(4)) {
            let Some([r, g, b]) = crate::overlay::x11::solid(pixel) else {
                continue;
            };
            if r.min(g).min(b) < 240 {
                coloured += 1;
                left += usize::from([b, g, r] == screen[..3]);
            }
        }
    }
    left * 20 > coloured
}

/// How an X11 window capture from the window's own Composite pixmap treated
/// the overlay: that pixmap never holds another window's pixels.
pub fn offscreen_window_capture_report() -> AgentOverlayCapture {
    if OVERLAY.may_show_pixels() {
        AgentOverlayCapture::excluded(X11_COMPOSITE_PIXMAP_METHOD)
    } else {
        AgentOverlayCapture::not_present()
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(target_os = "linux")]
    fn tile(pixels: Vec<u8>) -> cursor_overlay::Tile {
        cursor_overlay::Tile {
            session: "residue".into(),
            x: 0.0,
            y: 0.0,
            width: 2,
            height: 2,
            scale: 1.0,
            pixels: std::sync::Arc::new(pixels),
            serial: 1,
            pin: None,
            pose: cursor_overlay::Pose {
                at: (0.0, 0.0),
                target: (0.0, 0.0),
                fill: [94, 192, 232],
                label: None,
                clicks: 0,
                acted: 0,
            },
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn leftover_artwork_is_told_from_a_white_page() {
        let artwork = tile([[94, 192, 232, 255], [255; 4], [0; 4], [94, 192, 232, 255]].concat());
        let white = [255; 16];
        assert!(!artwork_left(&artwork, (0, 0), 2, &white));
        let mut screen = white;
        screen[12..15].copy_from_slice(&[232, 192, 94]);
        assert!(artwork_left(&artwork, (0, 0), 2, &screen));
        // Only the bottom row is on screen.
        assert!(artwork_left(&artwork, (0, 1), 2, &screen[8..]));
        assert!(!artwork_left(&artwork, (0, 1), 2, &white[8..]));
    }

    #[test]
    fn a_window_report_is_published_with_a_caveat_only_when_pixels_may_remain() {
        let mut structured = json!({"window_id": 7});
        let clean = AgentOverlayCapture::excluded(HIDDEN_METHOD);
        assert_eq!(publish_window_overlay_report(&mut structured, &clean), None);
        assert_eq!(
            structured["agent_overlay_capture"],
            json!({"status": "excluded", "method": HIDDEN_METHOD})
        );
        let unclean = AgentOverlayCapture::not_excluded("the window did not repaint");
        let note = publish_window_overlay_report(&mut structured, &unclean).unwrap();
        assert!(note.contains("the window did not repaint"), "{note}");
        assert!(!note.starts_with(';'));
    }
}

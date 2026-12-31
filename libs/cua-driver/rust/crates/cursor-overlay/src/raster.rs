// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Layer 2: one cursor drawn into one small tile.
//!
//! A tile covers the arrow, its click ripple and its label pill, never the
//! display. The hotspot sits on a whole device pixel, so a moving cursor keeps
//! the same pixels and a surface only has to move its window.

use std::sync::{Arc, OnceLock};

use fontdue::layout::{CoordinateSystem, Layout, LayoutSettings, TextStyle};
use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, PremultipliedColorU8,
    Rect, Stroke, Transform,
};

use crate::SessionKey;

pub const MAX_SESSION_LABEL_CHARS: usize = 28;
pub const BADGE_MAX_WIDTH: f32 = 188.0;
pub const BADGE_HEIGHT: f32 = 24.0;
/// Horizontal centre of the label pill, right of the hotspot.
pub const BADGE_CENTER_X: f32 = 8.0;
/// Top of the label pill, below the hotspot.
pub const BADGE_TOP: f32 = 34.0;

const FONT_SIZE: f32 = 11.5;
const BADGE_PADDING: f32 = 10.0;
/// Room for the arrow and the widest ripple around the hotspot.
const REACH: f32 = 26.0;
const ARROW_BOTTOM: f32 = 32.0;
const RIPPLE_RADIUS: std::ops::Range<f32> = 6.0..24.0;
/// A display never enlarges the cursor more than this, whatever it reports.
const MAX_SCALE: f64 = 8.0;

const DEFAULT_CURSOR_FILL: [u8; 3] = [94, 192, 232];
const SESSION_CURSOR_FILLS: [[u8; 3]; 9] = [
    [178, 132, 255],
    [247, 132, 170],
    [96, 218, 174],
    [244, 178, 66],
    [76, 204, 224],
    [221, 113, 236],
    [232, 82, 98],
    [184, 220, 54],
    [80, 126, 236],
];

/// The stable colour of one session's cursor, so concurrent sessions are easy
/// to tell apart. The anonymous cursor is Cua blue.
pub fn session_fill(session: &str) -> [u8; 3] {
    if session.is_empty() || session == crate::DEFAULT_CURSOR_KEY {
        return DEFAULT_CURSOR_FILL;
    }
    // Numbered and lettered runs (`run-1`, `run-b`) take neighbouring colours.
    let suffix = session.rsplit(['-', '_', '.']).next().unwrap_or(session);
    let mut letters = suffix.chars();
    let index = match (suffix.parse::<usize>(), letters.next(), letters.next()) {
        (Ok(number), ..) if number > 0 => number - 1,
        (_, Some(letter), None) if letter.is_ascii_alphabetic() => {
            usize::from(letter.to_ascii_lowercase() as u8 - b'a')
        }
        _ => session.chars().fold(2_166_136_261_u32, |hash, letter| {
            (hash ^ letter as u32).wrapping_mul(16_777_619)
        }) as usize,
    };
    SESSION_CURSOR_FILLS[index % SESSION_CURSOR_FILLS.len()]
}

/// Everything that decides a tile's pixels. Equal looks have equal pixels.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Look {
    pub fill: [u8; 3],
    pub label: Option<String>,
    /// Ripple progress, `0..1`.
    pub ripple: Option<f32>,
    pub pressed: bool,
    pub alpha: f32,
    /// Device pixels per logical point.
    pub scale: f32,
}

/// Premultiplied RGBA pixels and where the hotspot is in them.
#[derive(Debug)]
pub(crate) struct Raster {
    pub width: u32,
    pub height: u32,
    pub hotspot: (i32, i32),
    pub pixels: Vec<u8>,
}

/// One cursor to show, in the platform's screen units.
#[derive(Debug, Clone)]
pub struct Tile {
    pub session: SessionKey,
    /// Top-left corner on the desktop.
    pub x: f64,
    pub y: f64,
    /// Size in device pixels; `scale` of them make one screen unit.
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    /// Premultiplied RGBA rows, top first.
    pub pixels: Arc<Vec<u8>>,
    /// Changes exactly when `pixels` do.
    pub serial: u64,
    /// Stack directly above this window, or on top of the normal windows.
    pub pin: Option<u64>,
    /// For a compositor that draws the cursor itself.
    pub pose: Pose,
}

/// The cursor behind a [`Tile`].
#[derive(Debug, Clone, PartialEq)]
pub struct Pose {
    /// Where the hotspot is now.
    pub at: (f64, f64),
    /// Where the current glide ends.
    pub target: (f64, f64),
    pub fill: [u8; 3],
    pub label: Option<String>,
    /// Clicks so far.
    pub clicks: u64,
    /// Orders cursors by when they last acted.
    pub acted: u64,
}

impl Tile {
    /// Premultiplied BGRA, the byte order of every native surface.
    pub fn bgra(&self) -> Vec<u8> {
        let mut pixels = self.pixels.as_ref().clone();
        for pixel in pixels.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        pixels
    }

    /// Top-left corner in whole device pixels, where one screen unit is one.
    pub fn origin(&self) -> (i32, i32) {
        (self.x.round() as i32, self.y.round() as i32)
    }
}

pub(crate) fn sane_scale(scale: f64) -> f64 {
    if scale.is_finite() && scale > 0.0 {
        scale.clamp(0.5, MAX_SCALE)
    } else {
        1.0
    }
}

/// Convert an untrusted public session label into compact display text.
///
/// Only the painted text is shortened. The label and the session id that tools
/// report are never passed through here.
pub fn sanitize_session_label(input: &str) -> Option<String> {
    let words: String = input
        .chars()
        .filter(|letter| !letter.is_control() || letter.is_whitespace())
        .collect();
    let label = words.split_whitespace().collect::<Vec<_>>().join(" ");
    if label.chars().count() <= MAX_SESSION_LABEL_CHARS {
        return (!label.is_empty()).then_some(label);
    }
    let kept: String = label.chars().take(MAX_SESSION_LABEL_CHARS - 1).collect();
    Some(format!("{kept}…"))
}

fn font() -> Option<&'static fontdue::Font> {
    static FONT: OnceLock<Option<fontdue::Font>> = OnceLock::new();
    FONT.get_or_init(|| {
        let bytes: &[u8] = include_bytes!("../assets/Inter.ttf");
        fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default()).ok()
    })
    .as_ref()
}

struct Label {
    layout: Layout,
    left: f32,
    width: f32,
}

/// Lay out `text`, shortened until it fits the widest pill.
fn lay_out(font: &fontdue::Font, text: &str, scale: f32) -> Option<Label> {
    let mut text = sanitize_session_label(text)?;
    loop {
        let mut layout = Layout::new(CoordinateSystem::PositiveYDown);
        layout.reset(&LayoutSettings::default());
        layout.append(&[font], &TextStyle::new(&text, FONT_SIZE * scale, 0));
        let (left, right) = layout
            .glyphs()
            .iter()
            .filter(|glyph| glyph.width > 0)
            .fold((f32::MAX, f32::MIN), |(left, right), glyph| {
                (left.min(glyph.x), right.max(glyph.x + glyph.width as f32))
            });
        let width = right - left;
        if width <= 0.0 {
            return None;
        }
        if width <= (BADGE_MAX_WIDTH - 2.0 * BADGE_PADDING) * scale {
            return Some(Label {
                layout,
                left,
                width,
            });
        }
        let kept: String = text.trim_end_matches('…').to_owned();
        text = format!("{}…", &kept[..kept.char_indices().next_back()?.0]);
    }
}

fn solid([r, g, b]: [u8; 3], alpha: f32) -> Paint<'static> {
    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    paint.set_color(Color::from_rgba8(r, g, b, (alpha * 255.0).round() as u8));
    paint
}

/// The Cua dart, with its tip on the origin and its left edge upright.
fn arrow() -> Option<Path> {
    let mut path = PathBuilder::new();
    path.move_to(0.0, 0.0);
    path.cubic_to(-7.0, -2.0, -13.0, 3.0, -12.0, 11.0);
    path.line_to(9.0, 68.0);
    path.cubic_to(12.0, 76.0, 18.0, 76.0, 22.0, 69.0);
    path.line_to(31.0, 49.0);
    path.cubic_to(33.0, 45.0, 36.0, 42.0, 40.0, 40.0);
    path.line_to(53.0, 33.0);
    path.cubic_to(60.0, 29.0, 59.0, 23.0, 52.0, 20.0);
    path.close();
    path.finish()?.transform(Transform::from_rotate(20.0))
}

/// 42 points of artwork drawn on a 128 unit canvas.
const ARROW_SCALE: f32 = 42.0 / 128.0;

fn pill(rect: Rect) -> Option<Path> {
    const K: f32 = 0.552_284_8;
    let (left, top, right, bottom) = (rect.left(), rect.top(), rect.right(), rect.bottom());
    let radius = rect.height() / 2.0;
    let (near, middle) = (radius * (1.0 - K), top + radius);
    let mut path = PathBuilder::new();
    path.move_to(left + radius, top);
    path.line_to(right - radius, top);
    path.cubic_to(right - near, top, right, top + near, right, middle);
    path.cubic_to(
        right,
        bottom - near,
        right - near,
        bottom,
        right - radius,
        bottom,
    );
    path.line_to(left + radius, bottom);
    path.cubic_to(left + near, bottom, left, bottom - near, left, middle);
    path.cubic_to(left, top + near, left + near, top, left + radius, top);
    path.close();
    path.finish()
}

/// Mix `amount` of `tint` into `base`.
fn mix(base: [u8; 3], tint: [u8; 3], amount: f32) -> [u8; 3] {
    std::array::from_fn(|i| {
        (f32::from(base[i]) * (1.0 - amount) + f32::from(tint[i]) * amount).round() as u8
    })
}

pub(crate) fn rasterize(look: &Look) -> Option<Raster> {
    let scale = look.scale;
    let label = look
        .label
        .as_deref()
        .and_then(|text| Some((font()?, lay_out(font()?, text, scale)?)));
    let badge_width = label
        .as_ref()
        .map(|(_, label)| (label.width + 2.0 * BADGE_PADDING * scale).max(BADGE_HEIGHT * scale));

    let half = badge_width.map_or(0.0, |width| width / 2.0 + 2.0 * scale);
    let left = (REACH * scale).max(half - BADGE_CENTER_X * scale).ceil();
    let right = (REACH * scale).max(half + BADGE_CENTER_X * scale).ceil();
    let top = (REACH * scale).ceil();
    let bottom = if label.is_some() {
        BADGE_TOP + BADGE_HEIGHT + 2.0
    } else {
        ARROW_BOTTOM
    };
    let bottom = (bottom * scale).ceil();
    let (width, height) = ((left + right) as u32, (top + bottom) as u32);
    let mut pixmap = Pixmap::new(width, height)?;
    let points = Transform::from_scale(scale, scale).post_translate(left, top);

    if let Some(progress) = look.ripple {
        let progress = progress.clamp(0.0, 1.0);
        let radius = RIPPLE_RADIUS.start
            + (RIPPLE_RADIUS.end - RIPPLE_RADIUS.start)
                * crate::state::ease_out(progress.into()) as f32;
        let ring = PathBuilder::from_circle(0.0, 0.0, radius)?;
        let fade = 1.0 - progress;
        pixmap.fill_path(
            &ring,
            &solid(look.fill, 0.22 * fade),
            FillRule::Winding,
            points,
            None,
        );
        let stroke = Stroke {
            width: 2.0,
            ..Stroke::default()
        };
        pixmap.stroke_path(&ring, &solid(look.fill, 0.9 * fade), &stroke, points, None);
    }
    if look.pressed {
        let disc = PathBuilder::from_circle(0.0, 0.0, 12.0)?;
        pixmap.fill_path(
            &disc,
            &solid(look.fill, 0.35),
            FillRule::Winding,
            points,
            None,
        );
    }

    let arrow = arrow()?;
    let canvas = points.pre_scale(ARROW_SCALE, ARROW_SCALE);
    let mut stroke = Stroke {
        width: 8.0,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };
    // A faint dark edge keeps the white outline readable on white.
    pixmap.stroke_path(&arrow, &solid([0, 0, 0], 0.28), &stroke, canvas, None);
    pixmap.fill_path(
        &arrow,
        &solid(look.fill, 1.0),
        FillRule::Winding,
        canvas,
        None,
    );
    stroke.width = 5.0;
    pixmap.stroke_path(&arrow, &solid([255; 3], 1.0), &stroke, canvas, None);

    if let (Some((font, label)), Some(badge_width)) = (&label, badge_width) {
        let badge_left = left + BADGE_CENTER_X * scale - badge_width / 2.0;
        let rect = Rect::from_xywh(
            badge_left,
            top + BADGE_TOP * scale,
            badge_width,
            BADGE_HEIGHT * scale,
        )?;
        let outline = pill(rect)?;
        let body = solid(mix([20, 28, 36], look.fill, 0.38), 0.95);
        pixmap.fill_path(
            &outline,
            &body,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
        let rim = Stroke {
            width: scale,
            ..Stroke::default()
        };
        let light = solid(mix([255; 3], look.fill, 0.55), 0.8);
        pixmap.stroke_path(&outline, &light, &rim, Transform::identity(), None);

        let capital = font.metrics('H', FONT_SIZE * scale);
        let baseline = rect.top() + (rect.height() + capital.height as f32) / 2.0;
        let line = label
            .layout
            .lines()
            .and_then(|lines| lines.first().map(|line| line.baseline_y));
        let text_x = badge_left + (badge_width - label.width) / 2.0 - label.left;
        let text_y = baseline - line.unwrap_or_default();
        for glyph in label.layout.glyphs() {
            let (metrics, coverage) = font.rasterize_config(glyph.key);
            let x = (text_x + glyph.x).round() as i32;
            let y = (text_y + glyph.y).round() as i32;
            blend_white(&mut pixmap, (x, y), metrics.width, &coverage);
        }
    }

    if look.alpha < 1.0 {
        let alpha = (look.alpha.max(0.0) * 256.0) as u16;
        for channel in pixmap.data_mut() {
            *channel = ((u16::from(*channel) * alpha) >> 8) as u8;
        }
    }
    Some(Raster {
        width,
        height,
        hotspot: (left as i32, top as i32),
        pixels: pixmap.take(),
    })
}

/// Draw a glyph's coverage in white over the pixmap.
fn blend_white(pixmap: &mut Pixmap, (x, y): (i32, i32), width: usize, coverage: &[u8]) {
    let (across, down) = (pixmap.width() as i32, pixmap.height() as i32);
    for (index, &coverage) in coverage.iter().enumerate().filter(|(_, c)| **c > 0) {
        let (px, py) = (x + (index % width) as i32, y + (index / width) as i32);
        if !(0..across).contains(&px) || !(0..down).contains(&py) {
            continue;
        }
        let pixel = &mut pixmap.pixels_mut()[(py * across + px) as usize];
        let over =
            |under: u8| coverage + (u16::from(under) * u16::from(255 - coverage) / 255) as u8;
        let [r, g, b, a] = [pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()].map(over);
        if let Some(blended) = PremultipliedColorU8::from_rgba(r.min(a), g.min(a), b.min(a), a) {
            *pixel = blended;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn look(scale: f32) -> Look {
        Look {
            fill: session_fill("run-1"),
            label: None,
            ripple: None,
            pressed: false,
            alpha: 1.0,
            scale,
        }
    }

    fn pixel(raster: &Raster, x: f32, y: f32, scale: f32) -> [u8; 4] {
        let x = raster.hotspot.0 + (x * scale) as i32;
        let y = raster.hotspot.1 + (y * scale) as i32;
        let start = (y * raster.width as i32 + x) as usize * 4;
        raster.pixels[start..start + 4].try_into().unwrap()
    }

    fn painted(raster: &Raster) -> usize {
        raster.pixels.chunks_exact(4).filter(|p| p[3] > 0).count()
    }

    #[test]
    fn the_arrow_scales_with_the_display_and_stays_in_a_small_tile() {
        for scale in [1.0, 1.25, 1.5, 2.0, 3.0] {
            let raster = rasterize(&look(scale)).unwrap();
            assert!(raster.width as f32 <= 2.0 * REACH * scale + 2.0, "{scale}");
            assert!(raster.height as f32 <= (REACH + ARROW_BOTTOM) * scale + 2.0);
            let [r, g, b] = session_fill("run-1");
            assert_eq!(pixel(&raster, 3.0, 9.0, scale), [r, g, b, 255], "{scale}");
            assert_eq!(pixel(&raster, -20.0, -20.0, scale), [0; 4], "{scale}");
            // Nothing reaches the tile's edge, so nothing was cut off.
            let row = raster.width as usize * 4;
            let last = raster.pixels.len() - row;
            assert!(raster.pixels[..row].iter().all(|c| *c == 0), "{scale}");
            assert!(raster.pixels[last..].iter().all(|c| *c == 0), "{scale}");
        }
    }

    #[test]
    fn the_ripple_the_pressed_disc_and_the_label_add_pixels() {
        let plain = painted(&rasterize(&look(1.0)).unwrap());
        for change in [
            Look {
                ripple: Some(0.5),
                ..look(1.0)
            },
            Look {
                pressed: true,
                ..look(1.0)
            },
            Look {
                label: Some("Research run".into()),
                ..look(1.0)
            },
        ] {
            assert!(painted(&rasterize(&change).unwrap()) > plain, "{change:?}");
        }
    }

    #[test]
    fn the_label_is_white_text_on_a_pill_tinted_for_the_session() {
        let named = |fill| {
            let look = Look {
                label: Some("Research run".into()),
                fill,
                ..look(2.0)
            };
            rasterize(&look).unwrap()
        };
        let (a, b) = (named(session_fill("run-1")), named(session_fill("run-2")));
        assert_ne!(a.pixels, b.pixels);
        let edge = pixel(&a, BADGE_CENTER_X, BADGE_TOP + 3.0, 2.0);
        assert!(
            edge[2] > edge[1],
            "a purple session tints its pill: {edge:?}"
        );
        let text = a
            .pixels
            .chunks_exact(4)
            .filter(|p| p[..] == [255; 4])
            .count();
        let none = rasterize(&look(2.0)).unwrap();
        let outline = none
            .pixels
            .chunks_exact(4)
            .filter(|p| p[..] == [255; 4])
            .count();
        assert!(
            text > outline + 50,
            "{text} white pixels, {outline} without text"
        );
    }

    #[test]
    fn the_widest_label_fits_the_widest_pill() {
        for text in ["W".repeat(200), "word ".repeat(40), "漢".repeat(60)] {
            let raster = rasterize(&Look {
                label: Some(text),
                ..look(1.0)
            })
            .unwrap();
            assert!(raster.width as f32 <= BADGE_MAX_WIDTH + 2.0 * BADGE_CENTER_X + 6.0);
        }
    }

    #[test]
    fn a_fading_cursor_stays_premultiplied_and_ends_empty() {
        let half = rasterize(&Look {
            alpha: 0.5,
            ..look(1.0)
        })
        .unwrap();
        assert!(half
            .pixels
            .chunks_exact(4)
            .all(|p| p[..3].iter().all(|c| *c <= p[3])));
        assert_eq!(pixel(&half, 3.0, 9.0, 1.0)[3], 127);
        let gone = rasterize(&Look {
            alpha: 0.0,
            ..look(1.0)
        })
        .unwrap();
        assert_eq!(painted(&gone), 0);
    }

    #[test]
    fn labels_are_cleaned_for_display_only() {
        assert_eq!(
            sanitize_session_label("  Research\n\t run \u{7} ").as_deref(),
            Some("Research run")
        );
        assert_eq!(sanitize_session_label("\n\t"), None);
        let long = sanitize_session_label(&"abc".repeat(20)).unwrap();
        assert_eq!(long.chars().count(), MAX_SESSION_LABEL_CHARS);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn session_colours_are_stable_and_distinct_for_neighbouring_runs() {
        assert_eq!(session_fill("default"), DEFAULT_CURSOR_FILL);
        assert_eq!(session_fill("run-1"), session_fill("agent_1"));
        assert_ne!(session_fill("run-1"), session_fill("run-2"));
        assert_eq!(session_fill("run-a"), SESSION_CURSOR_FILLS[0]);
        assert_eq!(session_fill("a longer name"), session_fill("a longer name"));
    }
}

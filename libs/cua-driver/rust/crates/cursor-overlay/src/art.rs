// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The cursor's artwork: a dark satin arrow with a rim that shows its state,
//! and the light of a click.
//!
//! Every blurred picture is drawn once for a display scale and kept in an
//! [`Atlas`]. A frame only puts finished pictures on top of each other, so a
//! click costs no blur however many frames it takes.

use std::cell::OnceCell;

use tiny_skia::{
    BlendMode, Color, FillRule, FilterQuality, GradientStop, LineCap, LineJoin, LinearGradient,
    Mask, Paint, Path, PathBuilder, Pixmap, PixmapPaint, Point, PremultipliedColorU8, Shader,
    SpreadMode, Stroke, Transform,
};

use crate::state::{AgentCursorState, Light};

/// 42 points of artwork drawn on a 128 unit canvas.
const ARROW_SCALE: f32 = 42.0 / 128.0;
/// The arrow's tilt from its canvas, which makes its left edge upright.
const TILT: f32 = 20.0;
/// The tip on that canvas.
const TIP: (f32, f32) = (55.0, 30.0);
/// Rim widths and blurs are designed for an arrow with this many canvas units
/// to a pixel.
const DESIGN: f32 = 1.0 / 0.275;

/// Points the artwork reaches from the hotspot, its widest glow included.
pub(crate) const REACH_SIDE: f32 = 29.0;
pub(crate) const REACH_UP: f32 = 14.0;
pub(crate) const REACH_DOWN: f32 = 38.0;

type Rgb = [u8; 3];

const BODY: [Rgb; 2] = [[10, 17, 34], [5, 8, 17]];
const BODY_BLOCKED: Rgb = [71, 85, 105];
const RIM_BLOCKED: Rgb = [169, 182, 198];
const SATIN: Rgb = [169, 194, 234];
const HAZE: Rgb = [127, 166, 204];
const SHADOW: Rgb = [5, 11, 22];
const CYAN: Rgb = [34, 195, 255];
const BLOOM: Rgb = [15, 178, 255];
const FLASH_HAZE: Rgb = [196, 239, 255];
const STILL: [Rgb; 2] = [[12, 184, 255], [228, 250, 255]];

const BLOCKED_ALPHA: f32 = 0.72;

/// Whether `pixel` is a colour of the arrow's dark body, for tests that look
/// for the cursor in a screenshot.
pub fn is_body_color(pixel: [u8; 3]) -> bool {
    const SLACK: f32 = 3.0;
    (0..=8).any(|step| {
        let along = step as f32 / 8.0;
        (0..3).all(|i| {
            let (from, to) = (f32::from(BODY[0][i]), f32::from(BODY[1][i]));
            (f32::from(pixel[i]) - (from + (to - from) * along)).abs() <= SLACK
        })
    })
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
    path.finish()?.transform(Transform::from_rotate(TILT))
}

fn solid([r, g, b]: Rgb, alpha: f32) -> Shader<'static> {
    let mut color = Color::from_rgba8(r, g, b, 255);
    color.set_alpha(alpha);
    Shader::SolidColor(color)
}

/// A gradient between two points of the arrow's own canvas.
fn gradient(
    from: (f32, f32),
    to: (f32, f32),
    stops: &[(f32, Rgb, f32)],
) -> Option<Shader<'static>> {
    let stops = stops
        .iter()
        .map(|&(at, [r, g, b], alpha)| {
            let mut color = Color::from_rgba8(r, g, b, 255);
            color.set_alpha(alpha);
            GradientStop::new(at, color)
        })
        .collect();
    LinearGradient::new(
        Point::from_xy(from.0, from.1),
        Point::from_xy(to.0, to.1),
        stops,
        SpreadMode::Pad,
        Transform::from_rotate(TILT).pre_translate(-TIP.0, -TIP.1),
    )
}

/// A gradient along the body, from the tip to the tail.
fn along(stops: [(f32, Rgb); 2], alpha: f32) -> Option<Shader<'static>> {
    let stops = stops.map(|(at, color)| (at, color, alpha));
    gradient((50.0, 34.0), (88.0, 92.0), &stops)
}

/// The rim that tells the states apart.
fn rim(state: AgentCursorState, alpha: f32) -> Option<Shader<'static>> {
    let stops = match state {
        AgentCursorState::Idle => [(0.15, [242, 248, 255]), (1.0, [108, 203, 242])],
        AgentCursorState::Active => [(0.0, [165, 232, 255]), (0.5, CYAN)],
        AgentCursorState::Typing => [(0.4, [234, 245, 255]), (0.72, CYAN)],
        AgentCursorState::Approval => [(0.0, [255, 240, 204]), (0.6, [255, 176, 32])],
        AgentCursorState::Blocked => return Some(solid(RIM_BLOCKED, alpha)),
    };
    along(stops, alpha)
}

/// The soft light around the rim.
fn halo(state: AgentCursorState) -> Option<Shader<'static>> {
    match state {
        AgentCursorState::Idle => Some(solid(HAZE, 0.5)),
        AgentCursorState::Blocked => Some(solid(HAZE, 0.3)),
        _ => rim(state, 0.75),
    }
}

/// One finished picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layer {
    State(AgentCursorState),
    /// The wide glow of a click, under the arrow.
    Bloom,
    /// The white-hot rim of a click.
    Flash,
    /// The rim of a click without motion.
    Still,
}

impl Layer {
    const COUNT: usize = AgentCursorState::ALL.len() + 3;

    fn index(self) -> usize {
        match self {
            Self::State(state) => state as usize,
            Self::Bloom => Self::COUNT - 3,
            Self::Flash => Self::COUNT - 2,
            Self::Still => Self::COUNT - 1,
        }
    }
}

/// Every picture for one display scale, each drawn the first time it shows.
pub(crate) struct Atlas {
    scale: f32,
    /// The hotspot in every picture, on a whole pixel.
    tip: (f32, f32),
    size: (u32, u32),
    arrow: Path,
    layers: [OnceCell<Option<Pixmap>>; Layer::COUNT],
}

impl Atlas {
    pub fn new(scale: f32) -> Option<Self> {
        let side = (REACH_SIDE * scale).ceil();
        let (up, down) = ((REACH_UP * scale).ceil(), (REACH_DOWN * scale).ceil());
        Some(Self {
            scale,
            tip: (side, up),
            size: (2 * side as u32, (up + down) as u32),
            arrow: arrow()?,
            layers: Default::default(),
        })
    }

    pub fn scale(&self) -> f32 {
        self.scale
    }

    /// Pictures drawn so far.
    #[cfg(test)]
    pub fn drawn(&self) -> usize {
        self.layers.iter().filter(|l| l.get().is_some()).count()
    }

    fn layer(&self, layer: Layer) -> Option<&Pixmap> {
        self.layers[layer.index()]
            .get_or_init(|| self.draw(layer))
            .as_ref()
    }

    /// Put the cursor on `target` with its tip on `at`. A press shrinks it
    /// toward the tip, which never moves.
    pub fn paint(
        &self,
        target: &mut Pixmap,
        at: (f32, f32),
        state: AgentCursorState,
        light: &Light,
    ) -> Option<()> {
        let size = 1.0 - light.press;
        let place = Transform::from_translate(at.0, at.1)
            .pre_scale(size, size)
            .pre_translate(-self.tip.0, -self.tip.1);
        for (layer, opacity) in [
            (Layer::Bloom, light.bloom),
            (Layer::State(state), 1.0),
            (Layer::State(AgentCursorState::Active), light.lit),
            (Layer::Flash, light.flash),
            (Layer::Still, light.still),
        ] {
            if opacity > 0.0 {
                let paint = PixmapPaint {
                    opacity,
                    quality: FilterQuality::Bilinear,
                    ..PixmapPaint::default()
                };
                target.draw_pixmap(0, 0, self.layer(layer)?.as_ref(), &paint, place, None);
            }
        }
        Some(())
    }

    fn draw(&self, layer: Layer) -> Option<Pixmap> {
        let mut art = self.blank()?;
        match layer {
            Layer::State(state) => {
                let blocked = state == AgentCursorState::Blocked;
                over(&mut art, &self.glow(1.8, halo(state)?, 1.0)?);
                self.line(&mut art, 1.0, rim(state, 1.0)?, None);
                let body = if blocked {
                    solid(BODY_BLOCKED, 1.0)
                } else {
                    along([(0.0, BODY[0]), (1.0, BODY[1])], 1.0)?
                };
                self.fill(&mut art, body, BlendMode::SourceOver);
                if !blocked {
                    // The light on the edge of the satin, inside the body.
                    let mut inside = Mask::new(self.size.0, self.size.1)?;
                    inside.fill_path(&self.arrow, FillRule::Winding, true, self.canvas());
                    let satin = [(0.0, SATIN, 0.5), (0.55, SATIN, 0.0)];
                    let satin = gradient((66.0, 32.0), (78.0, 92.0), &satin)?;
                    self.line(&mut art, 0.8, satin, Some(&inside));
                }
                let mut whole = self.shadow(&art)?;
                over(&mut whole, &art);
                if blocked {
                    fade(&mut whole, BLOCKED_ALPHA);
                }
                return Some(whole);
            }
            Layer::Bloom => return self.glow(4.8, solid(BLOOM, 1.0), 1.9),
            Layer::Flash => {
                over(&mut art, &self.glow(1.9, solid(FLASH_HAZE, 1.0), 0.7)?);
                self.line(&mut art, 1.3, solid([255; 3], 1.0), None);
            }
            Layer::Still => {
                self.line(&mut art, 1.5, solid(STILL[0], 1.0), None);
                self.line(&mut art, 0.8, solid(STILL[1], 1.0), None);
            }
        }
        // This light is on the rim only: the body stays dark.
        self.fill(&mut art, solid([0; 3], 1.0), BlendMode::DestinationOut);
        Some(art)
    }

    fn blank(&self) -> Option<Pixmap> {
        Pixmap::new(self.size.0, self.size.1)
    }

    /// From the arrow's units to pixels.
    fn canvas(&self) -> Transform {
        let scale = ARROW_SCALE * self.scale;
        Transform::from_scale(scale, scale).post_translate(self.tip.0, self.tip.1)
    }

    fn fill(&self, art: &mut Pixmap, shader: Shader<'static>, blend_mode: BlendMode) {
        let paint = Paint {
            shader,
            blend_mode,
            ..Paint::default()
        };
        art.fill_path(&self.arrow, &paint, FillRule::Winding, self.canvas(), None);
    }

    /// The outline as a line that reaches `width` out from the body.
    fn line(&self, art: &mut Pixmap, width: f32, shader: Shader<'static>, mask: Option<&Mask>) {
        let paint = Paint {
            shader,
            ..Paint::default()
        };
        let stroke = Stroke {
            width: 2.0 * width * DESIGN,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        art.stroke_path(&self.arrow, &paint, &stroke, self.canvas(), mask);
    }

    fn glow(&self, width: f32, shader: Shader<'static>, sigma: f32) -> Option<Pixmap> {
        let mut art = self.blank()?;
        self.line(&mut art, width, shader, None);
        self.blur(&art, sigma, 0.0)
    }

    fn shadow(&self, art: &Pixmap) -> Option<Pixmap> {
        const ALPHA: f32 = 0.24;
        let mut dark = self.blank()?;
        for (to, from) in dark.pixels_mut().iter_mut().zip(art.pixels()) {
            let alpha = f32::from(from.alpha()) * ALPHA;
            let [r, g, b] = SHADOW.map(|channel| (f32::from(channel) * alpha / 255.0) as u8);
            if let Some(pixel) = PremultipliedColorU8::from_rgba(r, g, b, alpha.round() as u8) {
                *to = pixel;
            }
        }
        self.blur(&dark, 0.9, 0.8)
    }

    /// A Gaussian blur, moved down by `drop`. Lengths are design pixels.
    fn blur(&self, art: &Pixmap, sigma: f32, drop: f32) -> Option<Pixmap> {
        let pixels = DESIGN * ARROW_SCALE * self.scale;
        let across = Kernel::new(sigma * pixels, 0.0);
        let down = Kernel::new(sigma * pixels, drop * pixels);
        let (width, height) = (self.size.0 as usize, self.size.1 as usize);
        let source: Vec<[f32; 4]> = art
            .data()
            .chunks_exact(4)
            .map(|p| [0, 1, 2, 3].map(|i| f32::from(p[i])))
            .collect();
        let mut half = vec![[0.0; 4]; source.len()];
        across.apply(&source, &mut half, (width, 1), (height, width));
        let mut full = vec![[0.0; 4]; source.len()];
        down.apply(&half, &mut full, (height, width), (width, 1));
        let mut blurred = self.blank()?;
        for (to, from) in blurred.data_mut().chunks_exact_mut(4).zip(&full) {
            let alpha = from[3].round();
            for (to, from) in to.iter_mut().zip(from) {
                *to = from.round().min(alpha) as u8;
            }
        }
        Some(blurred)
    }
}

struct Kernel {
    weights: Vec<f32>,
    /// Pixels before the one a weighted sum is for.
    before: usize,
}

impl Kernel {
    fn new(sigma: f32, shift: f32) -> Self {
        let before = (3.0 * sigma + shift.abs()).ceil() as usize;
        let mut weights: Vec<f32> = (0..=2 * before)
            .map(|i| {
                let distance = i as f32 - before as f32 + shift;
                (-distance * distance / (2.0 * sigma * sigma)).exp()
            })
            .collect();
        let sum: f32 = weights.iter().sum();
        weights.iter_mut().for_each(|weight| *weight /= sum);
        Self { weights, before }
    }

    /// Blur every line. `length` and `lines` are each a count and the distance
    /// from one to the next.
    fn apply(
        &self,
        from: &[[f32; 4]],
        to: &mut [[f32; 4]],
        (length, step): (usize, usize),
        (lines, next): (usize, usize),
    ) {
        for line in 0..lines {
            for at in 0..length {
                let first = self.before.saturating_sub(at);
                let last = self.weights.len().min(length + self.before - at);
                let mut sum = [0.0_f32; 4];
                for (i, weight) in self.weights[first..last].iter().enumerate() {
                    let pixel = &from[line * next + (at + first + i - self.before) * step];
                    for (sum, channel) in sum.iter_mut().zip(pixel) {
                        *sum += channel * weight;
                    }
                }
                to[line * next + at * step] = sum;
            }
        }
    }
}

fn over(art: &mut Pixmap, top: &Pixmap) {
    let paint = PixmapPaint::default();
    art.draw_pixmap(0, 0, top.as_ref(), &paint, Transform::identity(), None);
}

/// Multiply every premultiplied channel.
pub(crate) fn fade(art: &mut Pixmap, alpha: f32) {
    let alpha = (alpha.clamp(0.0, 1.0) * 256.0) as u16;
    for channel in art.data_mut() {
        *channel = ((u16::from(*channel) * alpha) >> 8) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{breath, still_breath};

    const STATES: [AgentCursorState; 5] = AgentCursorState::ALL;

    fn atlas(scale: f32) -> Atlas {
        Atlas::new(scale).unwrap()
    }

    /// The cursor alone, in a tile as large as its artwork.
    fn painted(atlas: &Atlas, state: AgentCursorState, light: &Light) -> Pixmap {
        let mut target = atlas.blank().unwrap();
        atlas.paint(&mut target, atlas.tip, state, light).unwrap();
        target
    }

    /// The colour at a point of the 128 unit canvas.
    fn at(art: &Pixmap, atlas: &Atlas, x: f32, y: f32) -> [u8; 4] {
        let mut point = Point::from_xy(x - TIP.0, y - TIP.1);
        Transform::from_rotate(TILT)
            .post_concat(atlas.canvas())
            .map_point(&mut point);
        let pixel = art.pixel(point.x as u32, point.y as u32).unwrap();
        let color = pixel.demultiply();
        [color.red(), color.green(), color.blue(), color.alpha()]
    }

    fn near(found: [u8; 4], wanted: Rgb, slack: u8) -> bool {
        found[3] >= 250 && (0..3).all(|i| found[i].abs_diff(wanted[i]) <= slack)
    }

    /// Just outside the body, in the middle of the rim: beside the tip, and
    /// beside the tail.
    const RIM_TIP: (f32, f32) = (41.5, 42.0);
    const RIM_TAIL: (f32, f32) = (70.0, 105.5);

    #[test]
    fn every_state_has_its_own_rim_on_the_same_dark_body() {
        let atlas = atlas(4.0);
        let looks = STATES.map(|state| painted(&atlas, state, &Light::default()));
        for (state, tip, tail) in [
            (AgentCursorState::Idle, [242, 248, 255], [108, 203, 242]),
            (AgentCursorState::Active, [157, 230, 255], CYAN),
            (AgentCursorState::Typing, [234, 245, 255], CYAN),
            (AgentCursorState::Approval, [255, 237, 197], [255, 176, 32]),
        ] {
            let look = &looks[state as usize];
            let found = at(look, &atlas, RIM_TIP.0, RIM_TIP.1);
            assert!(near(found, tip, 14), "{state:?} tip {found:?}");
            let found = at(look, &atlas, RIM_TAIL.0, RIM_TAIL.1);
            assert!(near(found, tail, 14), "{state:?} tail {found:?}");
            let body = at(look, &atlas, 70.0, 75.0);
            assert!(
                body[3] == 255 && is_body_color([body[0], body[1], body[2]]),
                "{body:?}"
            );
        }
        for (a, look) in looks.iter().enumerate() {
            for other in &looks[a + 1..] {
                assert_ne!(look.data(), other.data());
            }
        }
    }

    #[test]
    fn a_blocked_cursor_is_slate_and_see_through() {
        let atlas = atlas(4.0);
        let look = painted(&atlas, AgentCursorState::Blocked, &Light::default());
        let [r, g, b, alpha] = at(&look, &atlas, 70.0, 75.0);
        assert!((182..=185).contains(&alpha), "{alpha}");
        assert!(near([r, g, b, 255], BODY_BLOCKED, 3), "{:?}", [r, g, b]);
    }

    /// The body covers exactly the pixels of the arrow's own path, in every
    /// state, with the tip on the hotspot.
    #[test]
    fn the_outline_and_its_hotspot_stay_where_they_were() {
        assert_eq!(arrow().unwrap().points()[0], Point::from_xy(0.0, 0.0));
        for scale in [1.0, 1.25, 2.0, 3.0] {
            let atlas = atlas(scale);
            assert_eq!(atlas.tip.0.fract() + atlas.tip.1.fract(), 0.0);
            let mut body = Mask::new(atlas.size.0, atlas.size.1).unwrap();
            // The outline of earlier releases: 42 points, tilted 20 degrees.
            let earlier = Transform::from_scale(scale * 42.0 / 128.0, scale * 42.0 / 128.0)
                .post_translate(atlas.tip.0, atlas.tip.1);
            body.fill_path(&arrow().unwrap(), FillRule::Winding, true, earlier);
            let mut inner = atlas.blank().unwrap();
            atlas.fill(&mut inner, solid([0; 3], 1.0), BlendMode::SourceOver);
            let filled: Vec<u8> = inner.pixels().iter().map(|p| p.alpha()).collect();
            assert_eq!(filled, body.data(), "{scale}");
            // No light of a click ever gets into the body.
            for layer in [Layer::Flash, Layer::Still] {
                let light = atlas.layer(layer).unwrap();
                let inside = light.pixels().iter().zip(body.data());
                assert!(inside
                    .filter(|(_, b)| **b == 255)
                    .all(|(p, _)| p.alpha() == 0));
            }
        }
    }

    #[test]
    fn a_press_shrinks_toward_a_tip_that_stays() {
        let atlas = atlas(4.0);
        let pressed = Light {
            press: 0.09,
            ..Light::default()
        };
        let bottom = |art: &Pixmap| {
            let row = |y| (0..art.width()).any(|x| art.pixel(x, y).unwrap().alpha() > 200);
            (0..art.height()).rev().find(|y| row(*y)).unwrap() as f32 - atlas.tip.1
        };
        let rest = painted(&atlas, AgentCursorState::Idle, &Light::default());
        let down = painted(&atlas, AgentCursorState::Idle, &pressed);
        let shrunk = bottom(&down) / bottom(&rest);
        assert!((shrunk - 0.91).abs() < 0.015, "{shrunk}");
        // The rim still starts just above the hotspot.
        let (x, y) = (atlas.tip.0 as u32, atlas.tip.1 as u32);
        for art in [&rest, &down] {
            assert!(art.pixel(x, y).unwrap().alpha() == 255);
            assert!(art.pixel(x, y - 12).unwrap().alpha() < 128);
        }
    }

    #[test]
    fn a_click_is_ice_white_at_its_peak_inside_a_cyan_glow() {
        let atlas = atlas(4.0);
        let idle = painted(&atlas, AgentCursorState::Idle, &Light::default());
        assert_eq!(
            idle.data(),
            painted(&atlas, AgentCursorState::Idle, &breath(0.0)).data()
        );
        let mut peak = breath(35.0);
        peak.press = 0.0; // Keep the points below in place.
        let peak = painted(&atlas, AgentCursorState::Idle, &peak);
        let rim = at(&peak, &atlas, RIM_TAIL.0, RIM_TAIL.1);
        assert!(near(rim, [255; 3], 2), "{rim:?}");
        // Farther out it is cyan: little red, much blue.
        let [r, _, b, alpha] = at(&peak, &atlas, 70.0, 120.0);
        assert!(r < 90 && b > 230 && alpha > 90, "{r} {b} {alpha}");
        let body = at(&peak, &atlas, 70.0, 75.0);
        assert!(is_body_color([body[0], body[1], body[2]]), "{body:?}");
        let over = painted(&atlas, AgentCursorState::Idle, &breath(260.0));
        assert_eq!(idle.data(), over.data());
    }

    #[test]
    fn a_click_draws_each_picture_once() {
        let atlas = atlas(2.0);
        painted(&atlas, AgentCursorState::Idle, &Light::default());
        assert_eq!(atlas.drawn(), 1);
        painted(&atlas, AgentCursorState::Idle, &breath(16.0));
        // The glow, the active rim and the flash.
        assert_eq!(atlas.drawn(), 4);
        let kept = |layer| atlas.layer(layer).unwrap().data().as_ptr();
        let before = [Layer::Bloom, Layer::Flash].map(kept);
        for frame in 0..60 {
            painted(
                &atlas,
                AgentCursorState::Idle,
                &breath(f64::from(frame) * 16.7),
            );
        }
        assert_eq!(atlas.drawn(), 4);
        assert_eq!([Layer::Bloom, Layer::Flash].map(kept), before);
    }

    #[test]
    fn a_click_without_motion_only_lights_the_rim() {
        let atlas = atlas(2.0);
        let idle = painted(&atlas, AgentCursorState::Idle, &Light::default());
        let lit = painted(&atlas, AgentCursorState::Idle, &still_breath(40.0));
        assert_ne!(idle.data(), lit.data());
        assert_eq!(atlas.drawn(), 2, "no glow and no flash");
        // Beyond the rim nothing changed: 1.5 design pixels and one of slack.
        let mut reach = Mask::new(atlas.size.0, atlas.size.1).unwrap();
        let mut line = atlas.blank().unwrap();
        atlas.line(&mut line, 2.2, solid([0; 3], 1.0), None);
        reach
            .data_mut()
            .copy_from_slice(&line.pixels().iter().map(|p| p.alpha()).collect::<Vec<_>>());
        let changed = idle.pixels().iter().zip(lit.pixels()).zip(reach.data());
        assert!(changed.filter(|(_, r)| **r == 0).all(|((a, b), _)| a == b));
    }

    #[test]
    fn no_artwork_reaches_the_edge_of_its_picture() {
        for scale in [0.5, 1.0, 1.5, 2.0, 3.0] {
            let atlas = atlas(scale);
            let layers = STATES.map(Layer::State);
            for layer in layers
                .into_iter()
                .chain([Layer::Bloom, Layer::Flash, Layer::Still])
            {
                let art = atlas.layer(layer).unwrap();
                let (right, bottom) = (art.width() - 1, art.height() - 1);
                let clear = |x, y| art.pixel(x, y).unwrap().alpha() == 0;
                assert!(
                    (0..=right).all(|x| clear(x, 0) && clear(x, bottom)),
                    "{layer:?}"
                );
                assert!(
                    (0..=bottom).all(|y| clear(0, y) && clear(right, y)),
                    "{layer:?}"
                );
            }
        }
    }
}

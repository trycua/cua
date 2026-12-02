// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Highlight shapes a session draws on its overlay layer with `annotate`.
//!
//! Annotations belong to one session's [`crate::RenderStateCore`], so they
//! share its key, z-order and lifecycle: `session_end` removes the session's
//! cursor and its annotations with it. They are visual only and live on the
//! same click-through overlay surface as the cursor, so they never take input
//! and the Driver's own desktop captures keep them out the same way they keep
//! the cursor out.
//!
//! Points are global logical screen points, the space `move_cursor` uses
//! without a target. Shapes paint whether or not the session's cursor is
//! currently shown, and each annotation expires after its own TTL, fading out
//! over its last [`ANNOTATION_FADE_SECS`].

use cua_driver_contract::{AnnotateInput, AnnotateOutput, AnnotationShapeKind};

/// Lifetime of an annotation whose call omits `ttl_ms`.
pub const DEFAULT_ANNOTATION_TTL_MS: u64 = 3_000;
/// Outline width, in logical points, of a shape whose call omits `stroke_width`.
pub const DEFAULT_ANNOTATION_STROKE_WIDTH: f64 = 3.0;
/// Final stretch of an annotation's TTL over which it fades out.
pub const ANNOTATION_FADE_SECS: f64 = 0.25;

/// One validated shape, ready to paint.
#[derive(Debug, Clone, PartialEq)]
pub struct AnnotationShape {
    pub kind: AnnotationShapeKind,
    /// Rect and ellipse: two opposite corners of the bounding box. Path: the
    /// polyline's vertices in order.
    pub points: Vec<(f64, f64)>,
    pub rgba: [u8; 4],
    /// Outline width in logical points.
    pub stroke_width: f64,
}

/// One `annotate` call's shapes and the time it has left.
#[derive(Debug, Clone, PartialEq)]
struct Annotation {
    shapes: Vec<AnnotationShape>,
    /// Seconds until it disappears; `None` stays until cleared.
    remaining_secs: Option<f64>,
}

/// A session's live annotations, in paint order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AnnotationLayer {
    items: Vec<Annotation>,
}

impl AnnotationLayer {
    /// Add one call's shapes. `ttl_ms == 0` keeps them until cleared.
    pub fn add(&mut self, shapes: Vec<AnnotationShape>, ttl_ms: u64) {
        if shapes.is_empty() {
            return;
        }
        let remaining_secs = (ttl_ms > 0).then(|| ttl_ms as f64 / 1000.0);
        self.items.push(Annotation {
            shapes,
            remaining_secs,
        });
    }

    /// Remove every annotation. Returns whether any was shown.
    pub fn clear(&mut self) -> bool {
        let had = !self.items.is_empty();
        self.items.clear();
        had
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Advance every TTL by `dt` seconds and drop the expired annotations.
    pub fn tick(&mut self, dt: f64) {
        let dt = if dt.is_finite() { dt.max(0.0) } else { 0.0 };
        for item in &mut self.items {
            if let Some(remaining) = item.remaining_secs.as_mut() {
                *remaining -= dt;
            }
        }
        self.items
            .retain(|item| item.remaining_secs.is_none_or(|remaining| remaining > 0.0));
    }

    /// Whether a live annotation has a TTL, so the render loop must keep
    /// ticking to fade it out and remove it on time.
    pub fn needs_frame_tick(&self) -> bool {
        self.items.iter().any(|item| item.remaining_secs.is_some())
    }

    /// Screen bounds `[x, y, width, height]` of every shape, grown by its
    /// stroke, for platforms that repaint only a damaged region. `None` when
    /// nothing is annotated.
    pub fn bounds(&self) -> Option<[f64; 4]> {
        let mut bounds: Option<[f64; 4]> = None;
        for shape in self.items.iter().flat_map(|item| &item.shapes) {
            let pad = shape.stroke_width / 2.0 + 2.0;
            for &(x, y) in &shape.points {
                let [x0, y0, x1, y1] = [x - pad, y - pad, x + pad, y + pad];
                bounds = Some(match bounds {
                    None => [x0, y0, x1, y1],
                    Some([a, b, c, d]) => [a.min(x0), b.min(y0), c.max(x1), d.max(y1)],
                });
            }
        }
        bounds.map(|[x0, y0, x1, y1]| [x0, y0, x1 - x0, y1 - y0])
    }

    /// Paint every shape into `pm`, whose top-left is the logical screen
    /// point `origin` and which holds `backing_scale` pixels per point.
    pub fn paint(
        &self,
        pm: &mut tiny_skia::Pixmap,
        origin_x: f64,
        origin_y: f64,
        backing_scale: f32,
    ) {
        let scale = f64::from(backing_scale.max(1.0));
        for item in &self.items {
            let fade = item.remaining_secs.map_or(1.0, |remaining| {
                (remaining / ANNOTATION_FADE_SECS).clamp(0.0, 1.0)
            });
            for shape in &item.shapes {
                paint_shape(pm, shape, origin_x, origin_y, scale, fade as f32);
            }
        }
    }
}

fn paint_shape(
    pm: &mut tiny_skia::Pixmap,
    shape: &AnnotationShape,
    origin_x: f64,
    origin_y: f64,
    scale: f64,
    fade: f32,
) {
    let to_px = |(x, y): (f64, f64)| {
        (
            ((x - origin_x) * scale) as f32,
            ((y - origin_y) * scale) as f32,
        )
    };
    let path = match shape.kind {
        AnnotationShapeKind::Rect | AnnotationShapeKind::Ellipse => {
            let [a, b] = [shape.points[0], shape.points[1]].map(to_px);
            let Some(rect) =
                tiny_skia::Rect::from_ltrb(a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1))
            else {
                return;
            };
            if shape.kind == AnnotationShapeKind::Rect {
                Some(tiny_skia::PathBuilder::from_rect(rect))
            } else {
                tiny_skia::PathBuilder::from_oval(rect)
            }
        }
        AnnotationShapeKind::Path => {
            let mut builder = tiny_skia::PathBuilder::new();
            let mut points = shape.points.iter().copied().map(to_px);
            let Some((x, y)) = points.next() else {
                return;
            };
            builder.move_to(x, y);
            for (x, y) in points {
                builder.line_to(x, y);
            }
            builder.finish()
        }
    };
    let Some(path) = path else {
        return;
    };
    let [r, g, b, a] = shape.rgba;
    let mut paint = tiny_skia::Paint::default();
    paint.set_color_rgba8(r, g, b, (f32::from(a) * fade).round() as u8);
    paint.anti_alias = true;
    let stroke = tiny_skia::Stroke {
        width: (shape.stroke_width * scale) as f32,
        line_cap: tiny_skia::LineCap::Round,
        line_join: tiny_skia::LineJoin::Round,
        ..Default::default()
    };
    pm.stroke_path(
        &path,
        &paint,
        &stroke,
        tiny_skia::Transform::identity(),
        None,
    );
}

/// Validate an `annotate` call and resolve its defaults. A shape without a
/// `color` takes `default_rgba`, the session's cursor color.
pub fn shapes_from_input(
    input: &AnnotateInput,
    default_rgba: [u8; 4],
) -> Result<Vec<AnnotationShape>, String> {
    if input.shapes.is_empty() {
        return Err("`shapes` must contain at least one shape.".into());
    }
    input
        .shapes
        .iter()
        .enumerate()
        .map(|(index, shape)| {
            let points: Vec<(f64, f64)> = shape.points.iter().map(|p| (p.x, p.y)).collect();
            if points.iter().any(|(x, y)| !x.is_finite() || !y.is_finite()) {
                return Err(format!("shapes[{index}].points must be finite numbers."));
            }
            match shape.kind {
                AnnotationShapeKind::Rect | AnnotationShapeKind::Ellipse
                    if points.len() != 2 =>
                {
                    return Err(format!(
                        "shapes[{index}]: a {} takes exactly two points, opposite corners of its bounding box.",
                        kind_name(shape.kind)
                    ));
                }
                AnnotationShapeKind::Path if points.len() < 2 => {
                    return Err(format!("shapes[{index}]: a path takes at least two points."));
                }
                _ => {}
            }
            let stroke_width = shape
                .stroke_width
                .unwrap_or(DEFAULT_ANNOTATION_STROKE_WIDTH);
            if !stroke_width.is_finite() || stroke_width <= 0.0 {
                return Err(format!(
                    "shapes[{index}].stroke_width must be a positive number."
                ));
            }
            let rgba = match shape.color.as_deref() {
                None => default_rgba,
                Some(color) => parse_color(color)
                    .ok_or_else(|| format!("shapes[{index}].color must be #RRGGBB or #RRGGBBAA."))?,
            };
            Ok(AnnotationShape {
                kind: shape.kind,
                points,
                rgba,
                stroke_width,
            })
        })
        .collect()
}

/// Resolve one `annotate` call for `session`: the overlay command to send
/// to that session's cursor and the call's structured result.
pub fn annotate_command(
    input: &AnnotateInput,
    session: &str,
) -> Result<(crate::OverlayCommand, AnnotateOutput), String> {
    let shapes = shapes_from_input(input, crate::session_fill_rgba(session))?;
    let ttl_ms = input.ttl_ms.unwrap_or(DEFAULT_ANNOTATION_TTL_MS);
    let output = AnnotateOutput {
        session: session.to_owned(),
        shapes: u32::try_from(shapes.len()).unwrap_or(u32::MAX),
        ttl_ms,
    };
    Ok((crate::OverlayCommand::Annotate { shapes, ttl_ms }, output))
}

/// The text result of an `annotate` call.
pub fn annotate_summary(output: &AnnotateOutput) -> String {
    let lifetime = if output.ttl_ms == 0 {
        "until cleared".to_owned()
    } else {
        format!("for {} ms", output.ttl_ms)
    };
    format!(
        "Annotated {} shape(s) for session '{}' {lifetime}.",
        output.shapes, output.session
    )
}

fn kind_name(kind: AnnotationShapeKind) -> &'static str {
    match kind {
        AnnotationShapeKind::Rect => "rect",
        AnnotationShapeKind::Ellipse => "ellipse",
        AnnotationShapeKind::Path => "path",
    }
}

/// Parse `#RRGGBB` or `#RRGGBBAA`.
pub fn parse_color(color: &str) -> Option<[u8; 4]> {
    let hex = color.strip_prefix('#')?;
    if !matches!(hex.len(), 6 | 8) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    Some([
        byte(0)?,
        byte(2)?,
        byte(4)?,
        if hex.len() == 8 { byte(6)? } else { 255 },
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_contract::{AnnotationPoint, AnnotationShapeInput};

    fn input(shapes: Vec<AnnotationShapeInput>) -> AnnotateInput {
        AnnotateInput {
            session: "s".into(),
            shapes,
            ttl_ms: None,
        }
    }

    fn shape(kind: AnnotationShapeKind, points: &[(f64, f64)]) -> AnnotationShapeInput {
        AnnotationShapeInput {
            kind,
            points: points
                .iter()
                .map(|&(x, y)| AnnotationPoint { x, y })
                .collect(),
            color: None,
            stroke_width: None,
        }
    }

    #[test]
    fn shapes_take_defaults_and_reject_malformed_geometry() {
        let fill = [1, 2, 3, 255];
        let parsed = shapes_from_input(
            &input(vec![shape(
                AnnotationShapeKind::Rect,
                &[(10.0, 20.0), (110.0, 70.0)],
            )]),
            fill,
        )
        .unwrap();
        assert_eq!(parsed[0].rgba, fill);
        assert_eq!(parsed[0].stroke_width, DEFAULT_ANNOTATION_STROKE_WIDTH);

        let mut colored = shape(AnnotationShapeKind::Path, &[(0.0, 0.0), (5.0, 5.0)]);
        colored.color = Some("#ff000080".into());
        colored.stroke_width = Some(6.0);
        let parsed = shapes_from_input(&input(vec![colored]), fill).unwrap();
        assert_eq!(parsed[0].rgba, [255, 0, 0, 128]);
        assert_eq!(parsed[0].stroke_width, 6.0);

        let refusal = |shapes| shapes_from_input(&input(shapes), fill).unwrap_err();
        assert_eq!(refusal(vec![]), "`shapes` must contain at least one shape.");
        assert_eq!(
            refusal(vec![shape(AnnotationShapeKind::Ellipse, &[(0.0, 0.0)])]),
            "shapes[0]: a ellipse takes exactly two points, opposite corners of its bounding box."
        );
        assert_eq!(
            refusal(vec![shape(AnnotationShapeKind::Path, &[(0.0, 0.0)])]),
            "shapes[0]: a path takes at least two points."
        );
        assert_eq!(
            refusal(vec![shape(
                AnnotationShapeKind::Rect,
                &[(f64::NAN, 0.0), (1.0, 1.0)]
            )]),
            "shapes[0].points must be finite numbers."
        );
        let mut bad_color = shape(AnnotationShapeKind::Rect, &[(0.0, 0.0), (1.0, 1.0)]);
        bad_color.color = Some("red".into());
        assert_eq!(
            refusal(vec![bad_color]),
            "shapes[0].color must be #RRGGBB or #RRGGBBAA."
        );
        let mut bad_width = shape(AnnotationShapeKind::Rect, &[(0.0, 0.0), (1.0, 1.0)]);
        bad_width.stroke_width = Some(0.0);
        assert_eq!(
            refusal(vec![bad_width]),
            "shapes[0].stroke_width must be a positive number."
        );
    }

    fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> AnnotationShape {
        AnnotationShape {
            kind: AnnotationShapeKind::Rect,
            points: vec![(x0, y0), (x1, y1)],
            rgba: [255, 0, 0, 255],
            stroke_width: 4.0,
        }
    }

    #[test]
    fn annotations_expire_after_their_ttl_and_persist_without_one() {
        let mut layer = AnnotationLayer::default();
        layer.add(vec![rect(0.0, 0.0, 10.0, 10.0)], 1_000);
        layer.add(vec![rect(50.0, 50.0, 60.0, 60.0)], 0);
        assert!(layer.needs_frame_tick());

        layer.tick(0.999);
        assert_eq!(layer.items.len(), 2, "still inside its TTL");
        layer.tick(0.002);
        assert_eq!(layer.items.len(), 1, "the timed annotation expired");
        assert!(!layer.needs_frame_tick(), "a persistent one rests still");
        layer.tick(3_600.0);
        assert!(!layer.is_empty(), "ttl 0 stays until cleared");
        assert!(layer.clear());
        assert!(layer.is_empty());
        assert!(!layer.clear());
    }

    #[test]
    fn bounds_cover_every_shape_and_its_stroke() {
        let mut layer = AnnotationLayer::default();
        assert_eq!(layer.bounds(), None);
        layer.add(vec![rect(10.0, 20.0, 30.0, 40.0)], 0);
        layer.add(vec![rect(-5.0, 100.0, 0.0, 120.0)], 0);
        // Pad = stroke / 2 + 2 = 4.
        assert_eq!(layer.bounds(), Some([-9.0, 16.0, 43.0, 108.0]));
    }

    #[test]
    fn shapes_paint_their_outline_at_the_surface_origin_and_scale() {
        let mut layer = AnnotationLayer::default();
        layer.add(vec![rect(110.0, 210.0, 130.0, 230.0)], 0);
        let mut pm = tiny_skia::Pixmap::new(100, 100).unwrap();
        // Surface top-left is (100, 200) at 2 px per point: the rect's top
        // edge runs along y = 20 px from x = 20 px to 60 px.
        layer.paint(&mut pm, 100.0, 200.0, 2.0);
        let alpha = |x: u32, y: u32| pm.pixel(x, y).unwrap().alpha();
        assert_eq!(alpha(40, 20), 255, "the outline is painted");
        assert_eq!(alpha(40, 40), 0, "the inside stays clear");
        assert_eq!(alpha(80, 80), 0, "outside the shape stays clear");
    }

    #[test]
    fn a_timed_annotation_fades_out_before_it_expires() {
        let mut layer = AnnotationLayer::default();
        layer.add(vec![rect(0.0, 0.0, 20.0, 20.0)], 1_000);
        let edge_alpha = |layer: &AnnotationLayer| {
            let mut pm = tiny_skia::Pixmap::new(30, 30).unwrap();
            layer.paint(&mut pm, 0.0, 0.0, 1.0);
            pm.pixel(10, 0).unwrap().alpha()
        };
        let opaque = edge_alpha(&layer);
        layer.tick(1.0 - ANNOTATION_FADE_SECS / 2.0);
        let fading = edge_alpha(&layer);
        assert!(fading > 0 && fading < opaque, "{fading} vs {opaque}");
    }

    #[test]
    fn an_annotate_call_defaults_to_the_session_color_and_a_short_ttl() {
        let (command, output) = annotate_command(
            &input(vec![shape(
                AnnotationShapeKind::Rect,
                &[(0.0, 0.0), (1.0, 1.0)],
            )]),
            "s",
        )
        .unwrap();
        let crate::OverlayCommand::Annotate { shapes, ttl_ms } = command else {
            panic!("annotate sends an Annotate command");
        };
        assert_eq!(ttl_ms, DEFAULT_ANNOTATION_TTL_MS);
        assert_eq!(shapes[0].rgba, crate::session_fill_rgba("s"));
        assert_eq!(
            output,
            AnnotateOutput {
                session: "s".into(),
                shapes: 1,
                ttl_ms: DEFAULT_ANNOTATION_TTL_MS
            }
        );
        assert_eq!(
            annotate_summary(&output),
            "Annotated 1 shape(s) for session 's' for 3000 ms."
        );
        assert_eq!(
            annotate_summary(&AnnotateOutput {
                ttl_ms: 0,
                ..output
            }),
            "Annotated 1 shape(s) for session 's' until cleared."
        );
    }

    #[test]
    fn colors_parse_as_hex_with_optional_alpha() {
        assert_eq!(parse_color("#0a0B0c"), Some([10, 11, 12, 255]));
        assert_eq!(parse_color("#0a0b0c80"), Some([10, 11, 12, 128]));
        assert_eq!(parse_color("0a0b0c"), None);
        assert_eq!(parse_color("#0a0b0"), None);
        assert_eq!(parse_color("#gg0000"), None);
    }
}

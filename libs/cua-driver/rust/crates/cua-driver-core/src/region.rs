// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Coordinates of a delivered image in its full action frame.
use crate::{
    image_utils::{CapturedImage, RgbaFrame},
    os::{Refusal, RefusalCode},
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Region {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

pub(crate) fn invalid() -> Refusal {
    Refusal::new(
        RefusalCode::InvalidArguments,
        "region must be a finite rectangle with positive width and height inside the image.",
    )
}

impl Region {
    pub fn full((w, h): (u32, u32)) -> Self {
        Self {
            x: 0.,
            y: 0.,
            width: w.into(),
            height: h.into(),
        }
    }

    pub fn check(self, (width, height): (f64, f64)) -> Result<Self, Refusal> {
        let Self {
            x,
            y,
            width: w,
            height: h,
        } = self;
        if x >= 0.
            && y >= 0.
            && w > 0.
            && h > 0.
            && x + w > x
            && y + h > y
            && x + w <= width
            && y + h <= height
            && [x, y, w, h].iter().all(|n| n.is_finite())
        {
            Ok(self)
        } else {
            Err(invalid())
        }
    }

    /// Snap only computed edges. Rounding a transformed right edge a single
    /// ulp above an integer would include an extra pixel or refuse a full crop.
    pub fn projected((x, y): (f64, f64), (right, bottom): (f64, f64)) -> Self {
        let edge = |v: f64| {
            if (v - v.round()).abs() <= 4. * f64::EPSILON * v.abs() {
                v.round()
            } else {
                v
            }
        };
        let (x, y) = (edge(x), edge(y));
        Self {
            x,
            y,
            width: edge(right) - x,
            height: edge(bottom) - y,
        }
    }

    /// Map a child rectangle in an image of size `grid` to this rectangle.
    pub fn subregion(self, child: Self, grid: (f64, f64)) -> Result<Self, Refusal> {
        let r = child.check(grid)?;
        let (sx, sy) = (self.width / grid.0, self.height / grid.1);
        let project = |x: f64, y: f64| (x.mul_add(sx, self.x), y.mul_add(sy, self.y));
        Ok(Self::projected(
            project(r.x, r.y),
            project(r.x + r.width, r.y + r.height),
        ))
    }
}

/// Without a reference, the rectangle counts native capture pixels. A region
/// read from an earlier image is already in full action coordinates. Refuse
/// it if the target resized between the two captures.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Crop {
    pub region: Region,
    pub native: Option<(u32, u32)>,
}

impl Crop {
    pub fn apply(
        self,
        image: CapturedImage,
        native: (u32, u32),
    ) -> Result<(CapturedImage, Region), Refusal> {
        let frame = image.into_rgba()?;
        let extent = Region::full((frame.width, frame.height));
        let raw = match self.native {
            None => self.region.check((extent.width, extent.height))?,
            Some(expected) if expected == native => {
                extent.subregion(self.region, (native.0.into(), native.1.into()))?
            }
            Some(_) => return Err(invalid()),
        };
        // Include the whole rectangle and publish the exact integral edges
        // we sampled. Do not lose the fractional origin on a scaled display.
        let (x, y) = (raw.x.floor() as u32, raw.y.floor() as u32);
        let right = (raw.x + raw.width).ceil() as u32;
        let bottom = (raw.y + raw.height).ceil() as u32;
        if right > frame.width || bottom > frame.height || right <= x || bottom <= y {
            return Err(invalid());
        }
        let (width, height) = (right - x, bottom - y);
        let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
        for row in frame
            .rgba
            .chunks_exact(frame.width as usize * 4)
            .skip(y as usize)
            .take(height as usize)
        {
            rgba.extend_from_slice(&row[x as usize * 4..right as usize * 4]);
        }
        let area = Region::full(native).subregion(
            Region {
                x: x.into(),
                y: y.into(),
                width: width.into(),
                height: height.into(),
            },
            (extent.width, extent.height),
        )?;
        Ok((
            CapturedImage::Rgba(RgbaFrame {
                width,
                height,
                rgba,
            }),
            area,
        ))
    }
}

#[test]
fn nested_zoom_keeps_the_last_pixel_on_fractional_scales() {
    let frame = Region::full((25, 20));
    let grid = (11., 9.);
    let full = frame.subregion(Region::full((11, 9)), grid).unwrap();
    assert_eq!(frame, full);
    let right = frame
        .subregion(
            Region {
                x: 3.,
                y: 1.,
                width: 8.,
                height: 8.,
            },
            grid,
        )
        .unwrap();
    assert_eq!((right.x + right.width, right.y + right.height), (25., 20.));
}

#[test]
fn native_pixels_are_selected_before_resize_and_mapped_to_logical_points() {
    let data = CapturedImage::Rgba(RgbaFrame {
        width: 8,
        height: 4,
        rgba: (0..128).collect(),
    });
    let crop = Crop {
        region: Region {
            x: 2.,
            y: 1.,
            width: 3.,
            height: 2.,
        },
        native: None,
    };
    let (image, area) = crop.apply(data, (4, 2)).unwrap();
    let pixels = image.into_rgba().unwrap();
    assert_eq!(pixels.rgba, (40..52).chain(72..84).collect::<Vec<_>>());
    assert_eq!(
        area,
        Region {
            x: 1.,
            y: 0.5,
            width: 1.5,
            height: 1.
        }
    );
    for value in [f64::NAN, f64::INFINITY, -1., 0.] {
        assert!(Region {
            width: value,
            ..area
        }
        .check((4., 2.))
        .is_err());
    }
}

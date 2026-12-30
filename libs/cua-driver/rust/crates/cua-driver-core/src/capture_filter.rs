// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Visibility at the native pixel boundary, before cropping, scaling, encoding,
//! registration or delivery to a live frame sink.

use crate::{
    accessibility::Frame,
    image_utils::RgbaFrame,
    os::{Refusal, RefusalCode},
};
use serde::{Deserialize, Serialize};

/// An empty filter uses the ordinary capture path. Exclusions always win over
/// an included window, including when the two come from different callers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CaptureFilter {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude_bundle_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude_pids: Vec<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty", deserialize_with = "included")]
    pub include_window_ids: Vec<u64>,
}

fn included<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<u64>, D::Error> {
    let ids = Vec::deserialize(d)?;
    if ids.is_empty() {
        return Err(serde::de::Error::custom(
            "include_window_ids must not be empty",
        ));
    }
    Ok(ids)
}

/// A visible surface in global input units. Do not use a title as identity.
/// A missing owner is masked whenever the filter needs that identity.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureWindow {
    pub id: u64,
    pub pid: Option<u32>,
    pub identifiers: Vec<String>,
    pub bounds: Frame,
}

pub(crate) fn valid_identifier(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 512
        && id.trim() == id
        && !id.contains(['/', '\\', '*', '?'])
        && !id.chars().any(char::is_control)
        && id.split('.').all(|part| !part.trim().is_empty())
}

fn matches_id(name: &str, id: &str) -> bool {
    // An application identifier also owns its dotted helper identifiers.
    // Match executable stems on systems that use .exe or .app.
    let filename = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let stem = |s: &str| {
        s.len()
            .checked_sub(4)
            .filter(|&n| {
                s.get(n..).is_some_and(|ext| {
                    ext.eq_ignore_ascii_case(".exe") || ext.eq_ignore_ascii_case(".app")
                })
            })
            .unwrap_or(s.len())
    };
    let id = &id[..stem(id)];
    filename
        .get(..id.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(id))
        && (filename.len() == id.len() || filename.as_bytes().get(id.len()) == Some(&b'.'))
}

impl CaptureFilter {
    pub fn is_empty(&self) -> bool {
        self.exclude_bundle_ids.is_empty()
            && self.exclude_pids.is_empty()
            && self.include_window_ids.is_empty()
    }

    pub fn validate(&self) -> Result<(), Refusal> {
        if self
            .exclude_bundle_ids
            .iter()
            .any(|id| !valid_identifier(id))
            || self.exclude_pids.contains(&0)
            || self.include_window_ids.contains(&0)
        {
            return Err(Refusal::new(RefusalCode::InvalidArguments,
                "capture_filter requires nonempty app identifiers and positive process and window IDs"));
        }
        Ok(())
    }

    pub fn excludes_id(&self, name: &str) -> bool {
        self.exclude_bundle_ids
            .iter()
            .any(|id| matches_id(name, id))
    }

    /// True for excluded owners and for identities that can't be checked.
    pub fn excludes<'a>(
        &self,
        pid: Option<u32>,
        identifiers: impl IntoIterator<Item = &'a str>,
    ) -> bool {
        if !self.exclude_pids.is_empty()
            && pid.is_none_or(|p| p == 0 || self.exclude_pids.contains(&p))
        {
            return true;
        }
        if self.exclude_bundle_ids.is_empty() {
            return false;
        }
        let mut known = false;
        for id in identifiers {
            if !id.trim().is_empty() {
                known = true;
                if self.excludes_id(id) {
                    return true;
                }
            }
        }
        !known
    }

    pub fn allows_window(&self, id: u64) -> bool {
        self.include_window_ids.is_empty() || self.include_window_ids.contains(&id)
    }

    pub fn allows(&self, window: &CaptureWindow) -> bool {
        self.allows_window(window.id)
            && !self.excludes(window.pid, window.identifiers.iter().map(String::as_str))
    }

    pub fn unavailable(detail: impl Into<std::borrow::Cow<'static, str>>) -> Refusal {
        Refusal::new(RefusalCode::CaptureUnavailable, detail).reason("capture_filter_unavailable")
    }

    /// For composited frames without an atomic OS snapshot, require matching
    /// surface geometry on both sides of the capture. An inconsistent frame
    /// is discarded before any crop, scale or delivery.
    pub fn mask_stable(
        &self,
        image: &mut RgbaFrame,
        extent: Frame,
        before: &[CaptureWindow],
        after: &[CaptureWindow],
    ) -> Result<(), Refusal> {
        let relevant = |w: &&CaptureWindow| !self.include_window_ids.is_empty() || !self.allows(w);
        if !before
            .iter()
            .filter(relevant)
            .eq(after.iter().filter(relevant))
        {
            return Err(Self::unavailable(
                "Window geometry changed during filtered capture",
            ));
        }
        self.mask(image, extent, before)
    }

    /// Apply to an unscaled, uncropped capture with a complete visible-window
    /// inventory in the same coordinate system. Opaque black has the same
    /// representation in every packed pixel format the driver accepts.
    pub fn mask(
        &self,
        image: &mut RgbaFrame,
        extent: Frame,
        windows: &[CaptureWindow],
    ) -> Result<(), Refusal> {
        if self.is_empty() {
            return Ok(());
        }
        self.validate()?;
        let (width, height) = image.dimensions()?;
        let [left, top, w, h] = checked(extent)?;
        let isolate = !self.include_window_ids.is_empty();
        let mut keep = Vec::new();
        let mut hide = Vec::new();
        for window in windows {
            let allowed = self.allows(window);
            if allowed && !isolate {
                continue;
            }
            let [x, y, dx, dy] = checked(window.bounds)?;
            // Round out to hide every touched pixel. Round in to keep only
            // pixels wholly inside a requested surface. A monitor's scale is
            // already represented by the ratio of pixels to input units.
            let edge = |p: f64, size: f64, pixels: u32, start: bool| {
                let p = p / size * f64::from(pixels);
                let rounded = if start == allowed {
                    p.ceil()
                } else {
                    p.floor()
                };
                (rounded as usize).min(pixels as usize)
            };
            let rect = (
                edge(x - left, w, width, true),
                edge(y - top, h, height, true),
                edge(x + dx - left, w, width, false),
                edge(y + dy - top, h, height, false),
            );
            if rect.0 < rect.2 && rect.1 < rect.3 {
                if allowed {
                    keep.push(rect)
                } else {
                    hide.push(rect)
                }
            }
        }
        let pixels = image.pixels.as_chunks_mut::<4>().0;
        let stride = width as usize;
        const BLACK: [u8; 4] = [0, 0, 0, 255];
        if isolate {
            // Copy only proven regions onto black. Even a missing or entirely
            // excluded inclusion set must never become a full-screen capture.
            let mut isolated = vec![BLACK; pixels.len()];
            for (x, y, right, bottom) in keep {
                for row in y..bottom {
                    let span = row * stride + x..row * stride + right;
                    isolated[span.clone()].copy_from_slice(&pixels[span]);
                }
            }
            pixels.copy_from_slice(&isolated);
        }
        // Even an included window can be translucent or partly covered.
        for (x, y, right, bottom) in hide {
            for row in y..bottom {
                pixels[row * stride + x..row * stride + right].fill(BLACK);
            }
        }
        Ok(())
    }
}

fn checked(frame: Frame) -> Result<[f64; 4], Refusal> {
    let [x, y, w, h] = frame.sides();
    if w <= 0. || h <= 0. || ![x, y, w, h, x + w, y + h].iter().all(|n| n.is_finite()) {
        return Err(CaptureFilter::unavailable(
            "Cannot establish window geometry for filtered capture",
        ));
    }
    Ok([x, y, w, h])
}

/// A request can add to the trusted session ceiling. Keep the source
/// guard through delivery, even when an SDK consumes the frame in process.
#[derive(Default, Clone)]
pub(crate) struct CaptureAccess {
    request: Option<Box<CaptureFilter>>,
    policy: Option<std::sync::Arc<crate::restrictions::Exclusions>>,
}

impl CaptureAccess {
    pub fn parse(args: &serde_json::Value) -> Result<Self, Refusal> {
        let Some(raw) = args.get("capture_filter") else {
            return Ok(Self::default());
        };
        let filter: CaptureFilter = serde_json::from_value(raw.clone()).map_err(|e| {
            Refusal::new(
                RefusalCode::InvalidArguments,
                format!("Invalid capture_filter: {e}"),
            )
        })?;
        filter.validate()?;
        Ok(Self {
            request: (!filter.is_empty()).then(|| Box::new(filter)),
            policy: None,
        })
    }

    pub fn narrow(&mut self, policy: &std::sync::Arc<crate::restrictions::Exclusions>) {
        if let Some(request) = &mut self.request {
            request.add_exclusions(&policy.filter);
        }
        self.policy = Some(policy.clone());
    }

    pub fn filter(&self) -> Option<&CaptureFilter> {
        self.request
            .as_deref()
            .or_else(|| self.policy.as_ref().map(|p| &p.filter))
    }

    pub fn verify(&self) -> Result<(), Refusal> {
        if let Some(policy) = &self.policy {
            policy.verify()?;
        }
        Ok(())
    }

    pub fn admit_window<B: crate::os::Os>(
        &self,
        os: &B,
        pid: u32,
        window: u64,
    ) -> Result<(), Refusal> {
        self.verify()?;
        if self.filter().is_some_and(|filter| {
            filter.excludes_target(os, pid, Some(window)) || os.window_owner(window) != Some(pid)
        }) {
            return Err(crate::restrictions::excluded_target());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image_utils::PixelFormat;

    fn window(id: u64, x: f64, w: f64) -> CaptureWindow {
        CaptureWindow {
            id,
            pid: Some(id as u32),
            identifiers: vec![format!("app{id}")],
            bounds: Frame::Points([x, -1., w, 2.]),
        }
    }

    #[test]
    fn masks_signed_fractional_edges_before_scaling_in_all_pixel_formats() {
        let filter = CaptureFilter {
            exclude_pids: vec![2],
            include_window_ids: vec![1, 2],
            ..Default::default()
        };
        for format in [
            PixelFormat::Rgba8,
            PixelFormat::Bgra8,
            PixelFormat::Rgbx8,
            PixelFormat::Bgrx8,
        ] {
            let mut frame = RgbaFrame {
                width: 12,
                height: 4,
                format,
                pixels: [255, 0, 255, 255].repeat(48),
            };
            let extent = Frame::Pixels(-6, -1, 6, 2);
            let windows = [
                window(1, -5.75, 5.),
                window(2, -4.2, 0.9),
                window(3, -2., 0.5),
            ];
            filter.mask(&mut frame, extent, &windows).unwrap();
            for y in 0..4 {
                for x in 0..12 {
                    let visible = matches!(x, 1 | 2 | 6 | 7 | 9);
                    assert_eq!(
                        frame.rgba_at(x, y),
                        if visible {
                            [255, 0, 255, 255]
                        } else {
                            [0, 0, 0, 255]
                        },
                        "x={x}"
                    );
                }
            }
            filter.mask(&mut frame, extent, &[]).unwrap();
            assert!(frame.pixels.chunks_exact(4).all(|p| p == [0, 0, 0, 255]));
        }
    }

    #[test]
    fn a_moved_protected_surface_prevents_publication() {
        let filter = CaptureFilter {
            exclude_pids: vec![2],
            ..Default::default()
        };
        let mut frame = RgbaFrame::from_bgra(vec![255; 16], 4, 1).unwrap();
        let mut before = window(2, 0., 1.);
        before.pid = Some(2);
        let mut after = before.clone();
        after.bounds = Frame::Pixels(3, 0, 1, 1);
        assert!(filter
            .mask_stable(&mut frame, Frame::Pixels(0, 0, 4, 1), &[before], &[after])
            .is_err());
    }

    #[test]
    fn a_filter_never_widens_on_bad_geometry_identity_or_input() {
        let filter = CaptureFilter {
            exclude_bundle_ids: vec!["Safe.Example".into()],
            ..Default::default()
        };
        assert!(filter.excludes(None, ["safe.example.helper"]));
        assert!(!filter.excludes(None, ["safe.example2"]));
        assert!(filter.excludes(None, []));
        assert!(serde_json::from_str::<CaptureFilter>(r#"{"include_window_ids":[]}"#).is_err());
        assert!(serde_json::from_str::<CaptureFilter>(r#"{"excluded_pid":4}"#).is_err());
        let mut frame = RgbaFrame::from_bgra(vec![1; 4], 1, 1).unwrap();
        let extent = Frame::Pixels(0, 0, 1, 1);
        let mut bad = window(2, f64::NAN, 2.);
        bad.pid = None;
        bad.identifiers.clear();
        assert!(filter.mask(&mut frame, extent, &[bad]).is_err());
        let before = frame.clone();
        CaptureFilter::default()
            .mask(&mut frame, extent, &[])
            .unwrap();
        assert_eq!(before, frame);
    }
}

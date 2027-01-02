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
/// an included window or menu bar, including when the two come from different
/// callers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CaptureFilter {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude_bundle_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude_pids: Vec<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty", deserialize_with = "included")]
    pub include_window_ids: Vec<u64>,
    /// Let a filtered macOS display capture show the menu bar, which it leaves
    /// out by default. This is a request: the driver still leaves the menu bar
    /// out unless it can verify that no excluded app draws in it. It narrows
    /// nothing, so it doesn't make a filter nonempty, and it can't be combined
    /// with `include_window_ids`. Other captures ignore it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub include_menu_bar: bool,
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

/// A visible surface as a recipient of desktop input. See
/// [`crate::os::Os::visible_surfaces`].
#[derive(Debug, Clone, PartialEq)]
pub struct InputSurface {
    pub window: CaptureWindow,
    /// Its place in the stack, 0 in front. `None` when the OS gives it none.
    pub depth: Option<usize>,
    /// It surely takes every press inside its bounds, so nothing behind it
    /// can. False for anything that is, or may be, partly click-through.
    pub absorbs: bool,
}

/// A complete visible-window inventory in Z-order, frontmost first.
/// Keep entries for the same window (e.g. a host and its app) adjacent.
pub type WindowsFrontToBack = [CaptureWindow];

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
        !self.has_exclusions() && self.include_window_ids.is_empty()
    }

    pub fn has_exclusions(&self) -> bool {
        !self.exclude_bundle_ids.is_empty() || !self.exclude_pids.is_empty()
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
        if self.include_menu_bar && !self.include_window_ids.is_empty() {
            return Err(Refusal::new(
                RefusalCode::InvalidArguments,
                "capture_filter cannot combine include_menu_bar with include_window_ids",
            ));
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
    /// surface geometry and stacking order on both sides of the capture.
    /// Discard an inconsistent frame before any crop, scale or delivery.
    pub fn mask_stable(
        &self,
        image: &mut RgbaFrame,
        extent: Frame,
        before: &WindowsFrontToBack,
        after: &WindowsFrontToBack,
    ) -> Result<(), Refusal> {
        let relevant = |w: &&CaptureWindow| !self.include_window_ids.is_empty() || !self.allows(w);
        if !before
            .iter()
            .filter(relevant)
            .eq(after.iter().filter(relevant))
        {
            return Err(Self::unavailable(
                "Window geometry or stacking order changed during filtered capture",
            ));
        }
        self.mask(image, extent, before)
    }

    /// Apply to an unscaled, uncropped capture. Supply all visible windows
    /// front to back in the same coordinate system. Opaque black has the
    /// same representation in every packed pixel format the driver accepts.
    pub fn mask(
        &self,
        image: &mut RgbaFrame,
        extent: Frame,
        windows: &WindowsFrontToBack,
    ) -> Result<(), Refusal> {
        if self.is_empty() {
            return Ok(());
        }
        self.validate()?;
        let (width, height) = image.dimensions()?;
        let [left, top, w, h] = bounds_of(extent)?;
        // Apply the scale directly so integral edges stay exact at native
        // resolution and on integer-scale displays.
        let (sx, sy) = (f64::from(width) / w, f64::from(height) / h);
        if !sx.is_finite() || !sy.is_finite() {
            return Err(Self::unavailable("Cannot establish the display scale"));
        }
        let isolate = !self.include_window_ids.is_empty();
        let mut layers = Vec::new();
        let mut exclusions = Vec::new();
        for window in windows.iter().rev() {
            let excluded = self.excludes(window.pid, window.identifiers.iter().map(String::as_str));
            if !isolate && !excluded {
                continue;
            }
            let allowed = !excluded && self.allows_window(window.id);
            let [x, y, dx, dy] = bounds_of(window.bounds)?;
            // Round out to hide every touched pixel. Round in to keep only
            // pixels wholly inside a requested surface.
            let edge = |p: f64, pixels: u32, start: bool| {
                let rounded = if start == allowed {
                    p.ceil()
                } else {
                    p.floor()
                };
                (rounded as usize).min(pixels as usize)
            };
            let rect = (
                edge((x - left) * sx, width, true),
                edge((y - top) * sy, height, true),
                edge((x + dx - left) * sx, width, false),
                edge((y + dy - top) * sy, height, false),
            );
            if rect.0 < rect.2 && rect.1 < rect.3 {
                if excluded {
                    exclusions.push(rect);
                } else if allowed || !layers.is_empty() {
                    // Nothing behind the backmost selection can occlude it.
                    layers.push((rect, allowed));
                }
            }
        }
        let pixels = image.pixels.as_chunks_mut::<4>().0;
        let stride = width as usize;
        const BLACK: [u8; 4] = [0, 0, 0, 255];
        if isolate {
            // Paint back to front. Each ordinary occluder erases only the
            // selections behind it. Missing selections leave opaque black.
            let mut isolated = vec![BLACK; pixels.len()];
            for ((x, y, right, bottom), allowed) in layers {
                for row in y..bottom {
                    let span = row * stride + x..row * stride + right;
                    if allowed {
                        isolated[span.clone()].copy_from_slice(&pixels[span]);
                    } else {
                        isolated[span].fill(BLACK);
                    }
                }
            }
            pixels.copy_from_slice(&isolated);
        }
        // An included window can be translucent. Exclusions at any depth
        // must win even over a selection painted later in the stack.
        for (x, y, right, bottom) in exclusions {
            for row in y..bottom {
                pixels[row * stride + x..row * stride + right].fill(BLACK);
            }
        }
        Ok(())
    }
}

/// The sides of a visible surface, or a refusal when they name no area.
pub(crate) fn bounds_of(frame: Frame) -> Result<[f64; 4], Refusal> {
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
    policy: Option<std::sync::Arc<crate::policy::Exclusions>>,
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
            // A menu bar request alone narrows nothing, but a session policy
            // can still turn this into a filtered capture.
            request: (filter != CaptureFilter::default()).then(|| Box::new(filter)),
            policy: None,
        })
    }

    pub fn narrow(&mut self, policy: &std::sync::Arc<crate::policy::Exclusions>) {
        if let Some(request) = &mut self.request {
            request.add_exclusions(&policy.filter);
        }
        self.policy = Some(policy.clone());
    }

    pub fn filter(&self) -> Option<&CaptureFilter> {
        self.request
            .as_deref()
            .filter(|request| !request.is_empty())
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
            return Err(crate::policy::excluded_target());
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

    fn assert_visible(filter: &CaptureFilter, front_to_back: &[CaptureWindow], visible: &[u32]) {
        let mut frame =
            RgbaFrame::from_bgra((0..16).flat_map(|i| [i, 2, 3, 255]).collect(), 8, 2).unwrap();
        let original = frame.clone();
        filter
            .mask(&mut frame, Frame::Pixels(0, -1, 8, 2), front_to_back)
            .unwrap();
        for y in 0..2 {
            for x in 0..8 {
                let expected = if visible.contains(&x) {
                    original.rgba_at(x, y)
                } else {
                    [0, 0, 0, 255]
                };
                assert_eq!(frame.rgba_at(x, y), expected, "at ({x}, {y})");
            }
        }
    }

    #[test]
    fn only_windows_in_front_occlude_an_included_window() {
        let filter = CaptureFilter {
            include_window_ids: vec![1],
            ..Default::default()
        };
        let target = window(1, 1., 6.);
        let background = window(2, 0., 8.);
        let sibling = window(3, 4., 4.);
        assert_visible(
            &filter,
            &[target.clone(), background.clone()],
            &[1, 2, 3, 4, 5, 6],
        );
        assert_visible(&filter, &[sibling, target, background], &[1, 2, 3]);
    }

    #[test]
    fn integral_edges_preserve_the_entire_selection_at_native_scale() {
        // Dividing the two edges by 90 before rescaling would trim both.
        let filter = CaptureFilter {
            include_window_ids: vec![1],
            ..Default::default()
        };
        let mut image = RgbaFrame::from_bgra(vec![255; 90 * 4], 90, 1).unwrap();
        let windows = [window(1, 29., 20.), window(2, 0., 90.)];
        filter
            .mask(&mut image, Frame::Pixels(0, 0, 90, 1), &windows)
            .unwrap();
        for x in 0..90 {
            let expected = if (29..49).contains(&x) {
                [255; 4]
            } else {
                [0, 0, 0, 255]
            };
            assert_eq!(image.rgba_at(x, 0), expected, "x={x}");
        }
    }

    #[test]
    fn interleaved_inclusions_follow_the_stack_not_request_order() {
        let windows = [
            window(4, 5., 1.),
            window(3, 3., 4.),
            window(2, 1., 4.),
            window(1, 0., 6.),
            window(5, 0., 8.),
        ];
        for include_window_ids in [vec![1, 3], vec![3, 1]] {
            let filter = CaptureFilter {
                include_window_ids,
                ..Default::default()
            };
            assert_visible(&filter, &windows, &[0, 3, 4, 6]);
        }
    }

    #[test]
    fn excluded_and_unverifiable_owners_stay_black_at_any_depth() {
        let mut filter = CaptureFilter {
            include_window_ids: vec![1, 2],
            exclude_pids: vec![2],
            ..Default::default()
        };
        let policy = crate::ExcludedAppsPolicy {
            exclude_bundle_ids: vec!["app3".into()],
            ..Default::default()
        };
        filter.add_exclusions(&policy.capture_filter().unwrap());
        let mut unknown = window(4, 6., 1.);
        unknown.pid = None;
        let protected = [window(2, 1., 2.), window(3, 4., 1.), unknown];
        let mut stack = protected.to_vec();
        stack.push(window(1, 0., 8.));
        assert_visible(&filter, &stack, &[0, 3, 5, 7]);
        stack.reverse();
        assert_visible(&filter, &stack, &[0, 3, 5, 7]);
        assert_visible(&filter, &protected, &[]);
    }

    #[test]
    fn a_restack_without_motion_prevents_publication() {
        let filter = CaptureFilter {
            include_window_ids: vec![1],
            ..Default::default()
        };
        let before = [window(1, 0., 4.), window(2, 0., 4.)];
        let mut after = before.clone();
        after.reverse();
        let mut frame = RgbaFrame::from_bgra(vec![255; 16], 4, 1).unwrap();
        assert!(filter
            .mask_stable(&mut frame, Frame::Pixels(0, 0, 4, 1), &before, &after)
            .is_err());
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
                window(3, -2., 0.5),
                window(1, -5.75, 5.),
                window(2, -4.2, 0.9),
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
    fn the_menu_bar_is_an_opt_in_that_leaves_existing_payloads_unchanged() {
        use serde_json::json;
        let old = json!({"exclude_pids": [2]});
        let filter: CaptureFilter = serde_json::from_value(old.clone()).unwrap();
        assert!(!filter.include_menu_bar && !CaptureFilter::default().include_menu_bar);
        assert_eq!(serde_json::to_value(&filter).unwrap(), old);
        assert_eq!(
            serde_json::to_value(CaptureFilter::default()).unwrap(),
            json!({})
        );
        let off: CaptureFilter =
            serde_json::from_value(json!({"exclude_pids": [2], "include_menu_bar": false}))
                .unwrap();
        assert_eq!(off, filter);

        let new = json!({"exclude_pids": [2], "include_menu_bar": true});
        let filter: CaptureFilter = serde_json::from_value(new.clone()).unwrap();
        assert!(filter.include_menu_bar);
        filter.validate().unwrap();
        assert_eq!(serde_json::to_value(&filter).unwrap(), new);
        for bad in [json!(null), json!(1), json!("true")] {
            assert!(
                serde_json::from_value::<CaptureFilter>(json!({"include_menu_bar": bad})).is_err()
            );
        }
    }

    #[test]
    fn a_window_allowlist_refuses_the_menu_bar() {
        let filter = CaptureFilter {
            include_window_ids: vec![1],
            include_menu_bar: true,
            ..Default::default()
        };
        assert_eq!(filter.validate().unwrap_err().code(), "invalid_arguments");
    }

    #[test]
    fn a_menu_bar_request_keeps_the_ordinary_path_and_survives_a_policy() {
        use serde_json::json;
        let request = json!({"capture_filter": {"include_menu_bar": true}});
        let mut access = CaptureAccess::parse(&request).unwrap();
        assert!(
            access.filter().is_none(),
            "nothing to filter without a policy"
        );
        let policy = |section: &str| {
            crate::HostPolicy::parse(section)
                .unwrap()
                .exclusions()
                .unwrap()
        };
        let rule = policy("excluded_apps: {exclude_pids: [7]}");
        access.narrow(&rule);
        let filter = access.filter().unwrap();
        assert!(filter.include_menu_bar);
        assert_eq!(filter.exclude_pids, [7]);

        // The policy alone never asks for it.
        for args in [json!({}), json!({"capture_filter": {"exclude_pids": [3]}})] {
            let mut access = CaptureAccess::parse(&args).unwrap();
            access.narrow(&rule);
            assert!(!access.filter().unwrap().include_menu_bar);
        }
        assert!(
            crate::HostPolicy::parse("excluded_apps: {exclude_pids: [7], include_menu_bar: true}")
                .is_err(),
            "a policy can only exclude"
        );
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

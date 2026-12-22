// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The only generic path from output pixels to a window. Both observations
//! must agree, including layout, identity and absence of an obstruction.
//! niri has an additional fractional-geometry proof in its own adapter.

use super::frame::{CaptureRefusal as Refusal, WindowPixels};
use crate::inventory::{self, Placement, Provider, WindowRecord};
use crate::layout::{FrameOutput, LayoutSnapshot, Output};
use anyhow::Result;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Plan {
    output: String,
    revision: [u8; 32],
    transform: u32,
    logical: Placement,
    oriented_size: (u32, u32),
    pixels: (u32, u32, u32, u32),
}

fn overlaps(a: Placement, b: Placement) -> bool {
    let axis = |l: i32, w: u32, r: i32, d: u32| {
        i64::from(l) < i64::from(r) + i64::from(d) && i64::from(r) < i64::from(l) + i64::from(w)
    };
    axis(a.x, a.width, b.x, b.width) && axis(a.y, a.height, b.y, b.height)
}

fn contained(r: Placement, o: &FrameOutput) -> bool {
    let axis = |l: i32, w: u32, r: i32, d: u32| {
        l >= r && i64::from(l) + i64::from(w) <= i64::from(r) + i64::from(d)
    };
    axis(r.x, r.width, o.x, o.width) && axis(r.y, r.height, o.y, o.height)
}

fn plan(target: &WindowRecord, others: &[WindowRecord], layout: &LayoutSnapshot) -> Result<Plan> {
    target.require_exact()?;
    if !matches!(target.provider, Provider::Sway | Provider::Umbriel) || !target.info.is_on_screen {
        return Err(Refusal::Identity.into());
    }
    let r = target
        .placement
        .filter(|r| r.width > 0 && r.height > 0)
        .ok_or(Refusal::Identity)?;
    let mut candidates = layout
        .outputs
        .iter()
        .filter(|o| o.powered && contained(r, &o.rect));
    let output = candidates.next().ok_or(Refusal::Spanning)?;
    if candidates.next().is_some() || output.rect.name.is_empty() {
        return Err(Refusal::Spanning.into());
    }
    for other in others
        .iter()
        .filter(|w| w.info.is_on_screen && w.key != target.key)
    {
        if matches!((target.info.z_index,other.info.z_index),(Some(front),Some(back)) if front>back)
        {
            continue;
        }
        if other
            .placement
            .is_none_or(|candidate| overlaps(r, candidate))
        {
            return Err(Refusal::Occluded.into());
        }
    }
    let oriented_size = output_size(output)?;
    // Require integral, wholly owned device pixels. Rounding outwards at
    // a fractional edge could include the neighbour's first column.
    let pixel = |v: i64, logical: u32, physical: u32| -> Result<u32> {
        let value = v.checked_mul(i64::from(physical)).ok_or(Refusal::Scale)?;
        if logical == 0 || value % i64::from(logical) != 0 {
            return Err(Refusal::Scale.into());
        }
        Ok(u32::try_from(value / i64::from(logical)).map_err(|_| Refusal::Scale)?)
    };
    let o = &output.rect;
    let pixels = (
        pixel(i64::from(r.x) - i64::from(o.x), o.width, oriented_size.0)?,
        pixel(i64::from(r.y) - i64::from(o.y), o.height, oriented_size.1)?,
        pixel(i64::from(r.width), o.width, oriented_size.0)?,
        pixel(i64::from(r.height), o.height, oriented_size.1)?,
    );
    Ok(Plan {
        output: o.name.clone(),
        transform: output.transform,
        logical: r,
        revision: layout.revision,
        oriented_size,
        pixels,
    })
}

pub(super) fn output_size(o: &Output) -> Result<(u32, u32)> {
    let (w, h) = crate::wayland::logical_output_size(o.mode, o.transform);
    let agrees = |d: u32, logical: u32| {
        d > 0 && logical > 0 && (f64::from(d) - f64::from(logical) * o.scale).abs() <= 1.0
    };
    if !agrees(w, o.rect.width) || !agrees(h, o.rect.height) || o.transform > 7 {
        return Err(Refusal::Scale.into());
    }
    Ok((w, h))
}

fn current(target: &WindowRecord, layout: &LayoutSnapshot) -> Result<Plan> {
    let owner = target.require_exact()?;
    let listing = inventory::list(None)?;
    if listing.partial_reason.is_some() || listing.provider != target.provider {
        return Err(Refusal::Identity.into());
    }
    let mut matches = listing.windows.iter().filter(|r| r.key == target.key);
    let observed = matches.next().ok_or(Refusal::Identity)?;
    if matches.next().is_some() || observed.require_exact()? != owner {
        return Err(Refusal::Identity.into());
    }
    if target.placement != observed.placement {
        return Err(Refusal::Changed.into());
    }
    plan(observed, &listing.windows, layout)
}

fn checked_crop(before: &Plan, after: &Plan, source: &[u8]) -> Result<WindowPixels> {
    if before != after {
        return Err(Refusal::Changed.into());
    }
    if super::png_dimensions_pub(source)? != before.oriented_size {
        return Err(Refusal::Scale.into());
    }
    let (x, y, w, h) = before.pixels;
    let frame = image::load_from_memory_with_format(source, image::ImageFormat::Png)?;
    if w == 0
        || h == 0
        || x.checked_add(w).is_none_or(|x| x > frame.width())
        || y.checked_add(h).is_none_or(|y| y > frame.height())
    {
        return Err(Refusal::Scale.into());
    }
    let mut image = frame.crop_imm(x, y, w, h);
    let r = before.logical;
    if (r.width, r.height) != (w, h) {
        image = image.resize_exact(r.width, r.height, image::imageops::FilterType::Triangle);
    }
    let mut encoded = std::io::Cursor::new(Vec::new());
    image.write_to(&mut encoded, image::ImageFormat::Png)?;
    Ok(WindowPixels::crop(
        encoded.into_inner(),
        "wlr_screencopy",
        before.output.clone(),
        before.revision,
    ))
}

pub(crate) fn verified(record: &WindowRecord, layout: &LayoutSnapshot) -> Result<WindowPixels> {
    let before = current(record, layout)?;
    let source = crate::wayland::overlay::without_cursor(|| {
        crate::wayland::named_output(&before.output, before.transform)
    })?;
    let live = LayoutSnapshot::current().map_err(|_| Refusal::Changed)?;
    if live.revision != before.revision {
        return Err(Refusal::Changed.into());
    }
    let after = current(record, &live)?;
    checked_crop(&before, &after, &source)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{DesktopFrame, Provider as LayoutProvider};

    fn sample() -> (LayoutSnapshot, WindowRecord) {
        let rect = FrameOutput {
            name: "left".into(),
            x: -200,
            y: 10,
            width: 200,
            height: 100,
        };
        let output = Output {
            rect: rect.clone(),
            mode: (400, 200),
            transform: 0,
            scale: 2.0,
            powered: true,
        };
        let layout = LayoutSnapshot::new(
            LayoutProvider::XdgOutput,
            DesktopFrame {
                x: rect.x,
                y: rect.y,
                width: rect.width,
                height: rect.height,
                outputs: vec![rect],
                scale: 2.0,
            },
            vec![output],
        )
        .unwrap();
        let record = WindowRecord::new(
            layout.generation,
            Provider::Sway,
            crate::x11::WindowInfo {
                xid: 5,
                pid: Some(std::process::id()),
                app_name: "app".into(),
                title: "t".into(),
                x: -150,
                y: 20,
                width: 70,
                height: 40,
                is_on_screen: true,
                z_index: None,
            },
        );
        (layout, record)
    }
    fn refused<T: std::fmt::Debug>(result: Result<T>, reason: Refusal) {
        assert_eq!(result.unwrap_err().downcast_ref::<Refusal>(), Some(&reason));
    }
    #[test]
    fn sway_unknown_stacking_or_hidden_or_unplaced_cannot_supply_pixels() {
        let (layout, mut target) = sample();
        let mut sibling = target.clone();
        sibling.key.id += 1;
        refused(
            plan(&target, &[sibling.clone()], &layout),
            Refusal::Occluded,
        );
        target.info.z_index = Some(1);
        sibling.info.z_index = Some(1);
        refused(
            plan(&target, &[sibling.clone()], &layout),
            Refusal::Occluded,
        );
        sibling.info.z_index = Some(0);
        assert!(plan(&target, &[sibling.clone()], &layout).is_ok());
        sibling.info.z_index = None;
        sibling.placement.as_mut().unwrap().x += 70;
        assert!(plan(&target, &[sibling.clone()], &layout).is_ok());
        sibling.placement = None;
        refused(plan(&target, &[sibling], &layout), Refusal::Occluded);
        target.info.is_on_screen = false;
        refused(plan(&target, &[], &layout), Refusal::Identity);
        target.info.is_on_screen = true;
        target.provider = Provider::Wlr;
        refused(plan(&target, &[], &layout), Refusal::Identity);
    }

    #[test]
    fn spanning_mismatched_scale_transform_and_output_change_fail_closed() {
        let (mut layout, mut target) = sample();
        let proof = plan(&target, &[], &layout).unwrap();
        let mut changed = proof.clone();
        changed.revision[0] ^= 1;
        refused(checked_crop(&proof, &changed, &[]), Refusal::Changed);
        let bad = cua_driver_core::image_utils::encode_rgba_to_png(&[0; 4], 1, 1).unwrap();
        refused(checked_crop(&proof, &proof, &bad), Refusal::Scale);
        layout.outputs[0].transform = 1;
        refused(plan(&target, &[], &layout), Refusal::Scale);
        layout.outputs[0].mode = (200, 400);
        assert!(plan(&target, &[], &layout).is_ok());
        layout.outputs[0].scale = 1.0;
        refused(plan(&target, &[], &layout), Refusal::Scale);
        target.placement.as_mut().unwrap().x = -60;
        refused(plan(&target, &[], &layout), Refusal::Spanning);
    }

    #[test]
    fn scaled_crop_uses_only_pixels_owned_by_window_even_with_negative_origin() {
        let (layout, target) = sample();
        let proof = plan(&target, &[], &layout).unwrap();
        assert_eq!(proof.pixels, (100, 20, 140, 80));
        let mut rgba = image::RgbaImage::from_pixel(400, 200, image::Rgba([19, 0, 0, 255]));
        for y in 20..100 {
            for x in 100..240 {
                rgba.put_pixel(x, y, image::Rgba([0, 88, 0, 255]));
            }
        }
        let png =
            cua_driver_core::image_utils::encode_rgba_to_png(rgba.as_raw(), 400, 200).unwrap();
        let image = checked_crop(&proof, &proof, &png)
            .unwrap()
            .image
            .into_png()
            .unwrap();
        let crop = image::load_from_memory(&image).unwrap().into_rgba8();
        assert_eq!(crop.dimensions(), (70, 40));
        assert!(crop.pixels().all(|px| px.0 == [0, 88, 0, 255]));
    }
}

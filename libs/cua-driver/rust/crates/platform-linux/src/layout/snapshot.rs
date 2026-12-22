// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::{
    frame::*,
    space::{DesktopFramePx, Point},
    x11,
};
use crate::session::{self, Compositor};
use crate::wayland::{hyprland, logical_layout, niri, umbriel_ipc};
use anyhow::{ensure, Result};
use cua_driver_core::capture_runtime::FrameStamp;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Provider {
    XRoot,
    RandR,
    Hyprland,
    Niri,
    Umbriel,
    XdgOutput,
    WlOutput,
}

/// An output advertised by the backend. Includes disabled/standby outputs
/// when the backend can report them, even when absent from the visible frame.
#[derive(Clone, Debug)]
pub(crate) struct Output {
    pub rect: FrameOutput,
    pub mode: (u32, u32),
    pub scale: f64,
    pub transform: u32,
    pub powered: bool,
}

#[derive(Clone, Debug)]
pub struct LayoutSnapshot {
    pub frame: DesktopFrame,
    pub(crate) outputs: Vec<Output>,
    pub(crate) provider: Provider,
    pub(crate) generation: u64,
    pub(crate) revision: [u8; 32],
    pub(crate) distorted: Option<logical_layout::DistortedCapture>,
    pub(crate) pointer: Option<(i32, i32, u32, u32)>,
    pub(crate) composite: bool,
}

impl LayoutSnapshot {
    pub fn current() -> Result<Self> {
        let session = session::current();
        let layout = match session.native() {
            None => x11::read()?,
            Some(Compositor::Hyprland) => hyprland::layout()?,
            Some(Compositor::Niri) => niri::layout()?,
            Some(Compositor::Umbriel) => umbriel_ipc::layout()?,
            Some(kind) => logical_layout::layout(kind)?,
        };
        ensure!(
            session.generation == layout.generation,
            "layout_changed: desktop session changed during observation"
        );
        Ok(layout)
    }

    pub(crate) fn new(
        provider: Provider,
        frame: DesktopFrame,
        outputs: Vec<Output>,
    ) -> Result<Self> {
        ensure!(
            valid_dimensions(frame.width, frame.height) && !outputs.is_empty(),
            "geometry_unavailable: no usable monitor layout"
        );
        let mut ordered: Vec<_> = outputs.iter().collect();
        ordered.sort_unstable_by_key(|o| &o.rect.name);
        ensure!(
            ordered
                .windows(2)
                .all(|pair| pair[0].rect.name != pair[1].rect.name),
            "geometry_unavailable: ambiguous output names"
        );
        let generation = session::current().generation;
        let mut hash = Sha256::new();
        hash.update(generation.to_le_bytes());
        hash.update([provider as u8]);
        hash.update(frame.x.to_le_bytes());
        hash.update(frame.y.to_le_bytes());
        hash.update(frame.width.to_le_bytes());
        hash.update(frame.height.to_le_bytes());
        for output in ordered {
            let rect = &output.rect;
            ensure!(
                output.scale.is_finite() && output.scale > 0.0,
                "geometry_unavailable: invalid output scale"
            );
            hash.update((rect.name.len() as u64).to_le_bytes());
            hash.update(rect.name.as_bytes());
            hash.update(rect.x.to_le_bytes());
            hash.update(rect.y.to_le_bytes());
            for dim in [
                rect.width,
                rect.height,
                output.mode.0,
                output.mode.1,
                output.transform,
            ] {
                hash.update(dim.to_le_bytes());
            }
            hash.update(output.scale.to_le_bytes());
            hash.update([u8::from(output.powered)]);
        }
        let pointer = Some((frame.x, frame.y, frame.width, frame.height));
        Ok(Self {
            frame,
            outputs,
            provider,
            generation,
            revision: hash.finalize().into(),
            pointer,
            distorted: None,
            composite: false,
        })
    }

    pub(crate) fn native_dimensions(
        &self,
    ) -> Result<cua_driver_core::capture_runtime::NativeActionDimensions> {
        Ok(
            cua_driver_core::capture_runtime::NativeActionDimensions::stamped(
                self.frame.width,
                self.frame.height,
                self.desktop_stamp(),
            )?,
        )
    }

    pub(crate) fn desktop_stamp(&self) -> FrameStamp {
        FrameStamp::from_digest(self.revision)
    }

    pub(crate) fn verify(&self) -> Result<()> {
        ensure!(
            self.revision == Self::current()?.revision,
            "layout_changed: monitor layout changed, call get_desktop_state again"
        );
        Ok(())
    }

    pub(crate) fn monitors(&self) -> Value {
        Value::Array(self.outputs.iter().map(|output|{
            let rect=&output.rect;
            let (x,y)=self.frame.from_layout(rect.x,rect.y);
            json!({"name":rect.name, "width":rect.width, "height":rect.height, "scale":output.scale,
                "powered":output.powered, "frame_x":output.powered.then_some(x), "frame_y":output.powered.then_some(y)})
        }).collect())
    }

    /// Only for drawing an overlay. Input must also pass the powered-output
    /// check, even on a single monitor.
    pub fn to_layout(&self, x: i32, y: i32) -> (i32, i32) {
        self.frame.to_layout(x, y)
    }

    pub fn input_layout(&self, x: i32, y: i32) -> Result<(i32, i32)> {
        let point = Point::<DesktopFramePx>::new(x, y).logical(self)?.xy();
        if let Some(distorted) = &self.distorted {
            distorted.admit(&self.frame, (x, y), point)?;
        }
        Ok(point)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(name: &str, x: i32, y: i32) -> Output {
        Output {
            rect: FrameOutput {
                name: name.into(),
                x,
                y,
                width: 100,
                height: 100,
            },
            mode: (150, 150),
            scale: 1.5,
            transform: 0,
            powered: true,
        }
    }

    fn layout(outputs: Vec<Output>) -> LayoutSnapshot {
        let visible: Vec<_> = outputs
            .iter()
            .filter(|o| o.powered)
            .map(|o| o.rect.clone())
            .collect();
        let (x, y, width, height) = bounding_box(&visible).unwrap();
        LayoutSnapshot::new(
            Provider::XdgOutput,
            DesktopFrame {
                x,
                y,
                width,
                height,
                outputs: visible,
                scale: 1.5,
            },
            outputs,
        )
        .unwrap()
    }

    #[test]
    fn multi_output_frame_adds_the_frame_origin_and_refuses_a_gap() {
        let space = layout(vec![output("A", 100, 50), output("B", 250, 50)]);
        assert_eq!(space.input_layout(0, 0).unwrap(), (100, 50));
        assert_eq!(space.input_layout(10, 10).unwrap(), (110, 60));
        assert_eq!(space.input_layout(160, 10).unwrap(), (260, 60));
        assert!(space.input_layout(125, 10).is_err());
    }

    #[test]
    fn every_pixel_of_a_negative_origin_layout_round_trips_and_no_gap_does() {
        let mut standby = output("C", -50, -25);
        standby.powered = false;
        let snapshot = layout(vec![output("A", -150, -25), standby, output("B", 50, 0)]);
        for x in -1..=300 {
            for y in -1..=125 {
                let point = snapshot.input_layout(x, y);
                let visible = ((0..100).contains(&x) && (0..100).contains(&y))
                    || ((200..300).contains(&x) && (25..125).contains(&y));
                assert_eq!(point.is_ok(), visible);
                if let Ok((lx, ly)) = point {
                    assert_eq!(snapshot.frame.from_layout(lx, ly), (x, y));
                }
            }
        }
    }

    #[test]
    fn layout_stamp_detects_equal_size_swaps_modes_scales_and_transforms_but_ignores_order() {
        let a = output("A", -100, 0);
        let b = output("B", 0, 0);
        let reference = layout(vec![a.clone(), b.clone()]).desktop_stamp();
        assert_eq!(
            layout(vec![b.clone(), a.clone()]).desktop_stamp(),
            reference
        );
        assert_ne!(
            layout(vec![output("B", -100, 0), output("A", 0, 0)]).desktop_stamp(),
            reference
        );
        for field in 0..3 {
            let mut changed = a.clone();
            match field {
                0 => changed.transform = 2,
                1 => changed.mode = (200, 200),
                _ => changed.scale = 2.0,
            }
            assert_ne!(layout(vec![changed, b.clone()]).desktop_stamp(), reference);
        }
    }
}

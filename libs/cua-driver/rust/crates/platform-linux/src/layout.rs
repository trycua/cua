// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One display observation for geometry, input, capture and admission. The
//! revision includes the placement and mode of each named output. Neither
//! announcement order nor window positions are part of that revision.

pub(crate) mod space {
    //! Typed conversions. Preserve the literal origin and reject out-of-range
    //! coordinates before an input protocol can clamp them to a different point.

    use std::marker::PhantomData;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct DesktopFramePx;
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct DesktopLogical;
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct WindowLocal;
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct CapturePx;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Point<S, N = i32> {
        x: N,
        y: N,
        space: PhantomData<S>,
    }

    impl<S, N> Point<S, N> {
        pub(crate) fn new(x: N, y: N) -> Self {
            Self {
                x,
                y,
                space: PhantomData,
            }
        }
        pub(crate) fn xy(self) -> (N, N) {
            (self.x, self.y)
        }
    }
    #[cfg(target_os = "linux")]
    pub use native::Aimed;
    #[cfg(target_os = "linux")]
    pub(crate) use native::*;

    #[cfg(target_os = "linux")]
    mod native {
        use crate::inventory::{self, Placement, WindowBasis, WindowKey, WindowRecord};
        use crate::layout::LayoutSnapshot;
        use anyhow::{ensure, Context};

        use super::{DesktopFramePx, DesktopLogical, Point, WindowLocal};
        impl<S> Point<S> {
            fn offset<T>(self, origin: (i32, i32)) -> Result<Point<T>, GeometryRefusal> {
                Ok(Point::new(
                    self.x
                        .checked_add(origin.0)
                        .ok_or(GeometryRefusal::Overflow)?,
                    self.y
                        .checked_add(origin.1)
                        .ok_or(GeometryRefusal::Overflow)?,
                ))
            }
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum GeometryRefusal {
            Overflow,
            OutsideLayout,
            OutsideWindow,
            Unplaced,
        }

        impl std::fmt::Display for GeometryRefusal {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(match self {
                    Self::Overflow => "geometry_unavailable: coordinate overflow",
                    Self::OutsideLayout => "desktop point is not on a powered monitor in the current layout, call get_desktop_state again",
                    Self::OutsideWindow => "point is outside the target window",
                    Self::Unplaced => "geometry_unavailable: no exact placement for the target window",
                })
            }
        }
        impl std::error::Error for GeometryRefusal {}

        impl Point<DesktopFramePx> {
            pub(crate) fn logical(
                self,
                layout: &LayoutSnapshot,
            ) -> Result<Point<DesktopLogical>, GeometryRefusal> {
                self.offset::<DesktopLogical>((layout.frame.x, layout.frame.y))?
                    .on_output(layout)
            }
        }

        impl Point<DesktopLogical> {
            pub(crate) fn on_output(
                self,
                layout: &LayoutSnapshot,
            ) -> Result<Self, GeometryRefusal> {
                if layout
                    .outputs
                    .iter()
                    .any(|o| o.powered && o.rect.contains(self.x, self.y))
                {
                    Ok(self)
                } else {
                    Err(GeometryRefusal::OutsideLayout)
                }
            }
        }

        impl Point<WindowLocal> {
            pub(crate) fn logical(
                self,
                rect: (i32, i32, u32, u32),
            ) -> Result<Point<DesktopLogical>, GeometryRefusal> {
                if self.x < 0 || self.y < 0 || self.x as u32 >= rect.2 || self.y as u32 >= rect.3 {
                    return Err(GeometryRefusal::OutsideWindow);
                }
                self.offset((rect.0, rect.1))
            }
        }

        /// The only coordinates admitted to a native pointer sender. Window
        /// identity, placement and layout travel together from translation to
        /// each send, including a send delayed by portal consent.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct Aimed {
            point: Point<DesktopLogical>,
            revision: [u8; 32],
            target: Option<(WindowBasis, Placement)>,
        }

        impl Aimed {
            /// Resolve a pixel of the currently reported desktop frame.
            pub fn on_desktop(x: i32, y: i32) -> anyhow::Result<Self> {
                Self::desktop(&LayoutSnapshot::current()?, x, y)
            }

            pub(crate) fn window(id: u64, x: i32, y: i32) -> anyhow::Result<Self> {
                Self::from_inventory(None, id, x, y)
            }
            pub(crate) fn for_owner(pid: u32, id: u64, x: i32, y: i32) -> anyhow::Result<Self> {
                Self::from_inventory(Some(pid), id, x, y)
            }
            fn from_inventory(pid: Option<u32>, id: u64, x: i32, y: i32) -> anyhow::Result<Self> {
                let record = inventory::resolve(WindowKey::current(id), pid)?;
                if record.placement.is_none() {
                    if let Some(error) = missing_geometry_reason(id) {
                        return Err(error);
                    }
                }
                Self::local(&LayoutSnapshot::current()?, &record, Point::new(x, y))
            }

            pub(crate) fn local(
                layout: &LayoutSnapshot,
                record: &WindowRecord,
                point: Point<WindowLocal>,
            ) -> anyhow::Result<Self> {
                record.require_exact()?;
                let rect = record.placement.ok_or(GeometryRefusal::Unplaced)?;
                let basis = record.basis().context("surface_identity_unproven")?;
                ensure!(basis.key.generation == layout.generation, "layout_changed");
                Ok(Self {
                    point: point.logical(rect.tuple())?.on_output(layout)?,
                    revision: layout.revision,
                    target: Some((basis, rect)),
                })
            }

            /// AT-SPI may supply a logical screen point for an exact element.
            /// Prove it belongs to the target before using the shared pointer.
            pub(crate) fn element(pid: u32, id: u64, x: i32, y: i32) -> anyhow::Result<Self> {
                let record = inventory::exact(pid, id)?;
                let rect = record.placement.ok_or(GeometryRefusal::Unplaced)?;
                let local = Point::new(
                    x.checked_sub(rect.x).ok_or(GeometryRefusal::Overflow)?,
                    y.checked_sub(rect.y).ok_or(GeometryRefusal::Overflow)?,
                );
                Self::local(&LayoutSnapshot::current()?, &record, local)
            }

            pub(crate) fn desktop(layout: &LayoutSnapshot, x: i32, y: i32) -> anyhow::Result<Self> {
                let (x, y) = layout.input_layout(x, y)?;
                Ok(Self {
                    point: Point::new(x, y),
                    revision: layout.revision,
                    target: None,
                })
            }

            pub(crate) fn xy(self) -> (i32, i32) {
                self.point.xy()
            }
            pub(crate) fn window_id(self) -> Option<u64> {
                self.target.map(|(b, _)| b.key.id)
            }
            pub(crate) fn placement(self) -> Option<Placement> {
                self.target.map(|(_, p)| p)
            }

            pub(crate) fn check(
                self,
                layout: &LayoutSnapshot,
                window: Option<&WindowRecord>,
            ) -> anyhow::Result<()> {
                ensure!(
                    self.revision == layout.revision,
                    "layout_changed: target monitor changed"
                );
                let actual = window
                    .map(|w| -> anyhow::Result<_> {
                        Ok((
                            w.basis().context("surface_identity_unproven")?,
                            w.placement.ok_or(GeometryRefusal::Unplaced)?,
                        ))
                    })
                    .transpose()?;
                ensure!(self.target == actual, "geometry_changed: window moved, resized or changed owner, take a new screenshot");
                Ok(())
            }

            pub(crate) fn same_target(self, other: Self) -> bool {
                self.target == other.target && self.revision == other.revision
            }

            /// Check an exact, focus-independent route before sending local input.
            pub(crate) fn check_target(self, pid: u32, id: u64) -> anyhow::Result<()> {
                let window = inventory::exact(pid, id)?;
                self.check(&LayoutSnapshot::current()?, Some(&window))
            }
            pub(crate) fn holds(self) -> anyhow::Result<()> {
                #[cfg(test)]
                if self.revision == [0; 32] {
                    return Ok(());
                }

                let record = self
                    .target
                    .map(|(basis, _)| inventory::resolve(basis.key, Some(basis.owner.pid)))
                    .transpose()?;
                self.check(&LayoutSnapshot::current()?, record.as_ref())?;
                if let Some(window) = record {
                    ensure!(
                        window.has_focus()?,
                        "foreground_unavailable: target lost focus before pointer input"
                    );
                }
                Ok(())
            }

            #[cfg(test)]
            pub(crate) fn fixture((x, y): (i32, i32), placement: Option<Placement>) -> Self {
                Self {
                    point: Point::new(x, y),
                    revision: [0; 32],
                    target: placement.map(|r| {
                        (
                            WindowBasis {
                                key: WindowKey::current(7),
                                owner: crate::session::ProcessInstance::read(std::process::id())
                                    .unwrap(),
                                provider: inventory::Provider::Niri,
                                size: (r.width, r.height),
                                content_offset: (0, 0),
                            },
                            r,
                        )
                    }),
                }
            }
        }

        pub(crate) fn missing_geometry_reason(window_id: u64) -> Option<anyhow::Error> {
            if crate::session::native_is(crate::session::Compositor::Niri) {
                return crate::wayland::niri::tiled_refusal(window_id);
            }
            None
        }

        pub(crate) fn placement(window_id: u64) -> anyhow::Result<(i32, i32, u32, u32)> {
            if !crate::session::is_wayland() {
                return crate::x11::XWindow::target(window_id)?.geometry();
            }
            let record = inventory::resolve(WindowKey::current(window_id), None)?;
            record.require_exact()?;
            Ok(record.placement.ok_or(GeometryRefusal::Unplaced)?.tuple())
        }

        pub(crate) fn local_to_screen(
            window_id: u64,
            x: f64,
            y: f64,
        ) -> anyhow::Result<(f64, f64)> {
            let (ox, oy, _, _) = placement(window_id)?;
            Ok((f64::from(ox) + x, f64::from(oy) + y))
        }

        pub(crate) fn desktop_to_local(
            window_id: u64,
            x: f64,
            y: f64,
        ) -> anyhow::Result<(f64, f64)> {
            if crate::session::native_is(crate::session::Compositor::Niri) {
                return Err(crate::wayland::niri::desktop_frame_window_refusal(
                    window_id,
                ));
            }
            let layout = LayoutSnapshot::current()?;
            layout.input_layout(x.round() as i32, y.round() as i32)?;
            let (ox, oy, _, _) = placement(window_id)?;
            Ok((
                x + f64::from(layout.frame.x) - f64::from(ox),
                y + f64::from(layout.frame.y) - f64::from(oy),
            ))
        }

        pub(crate) fn window_center(window_id: u64) -> anyhow::Result<(i32, i32)> {
            let rect = placement(window_id)?;
            let center =
                Point::<WindowLocal>::new(i32::try_from(rect.2 / 2)?, i32::try_from(rect.3 / 2)?);
            Ok(center.logical(rect)?.xy())
        }
    }
    use cua_driver_core::capture_runtime::ScreenshotToActionTransform;
    /// Screenshot-to-action scaling for a capture encoded at `encoded` pixels of
    /// a `native` action frame. The resizer preserves aspect ratio before rounding
    /// each encoded axis, so both ratios are derived independently: a one-pixel
    /// rounded height must not skew Y coordinates.
    pub(crate) fn scaled_transform(
        encoded: (u32, u32),
        native: (u32, u32),
    ) -> anyhow::Result<ScreenshotToActionTransform> {
        anyhow::ensure!(
            encoded.0 > 0 && encoded.1 > 0,
            "capture has an empty encoded frame: {}x{}",
            encoded.0,
            encoded.1
        );
        let scale_x = f64::from(native.0) / f64::from(encoded.0);
        let scale_y = f64::from(native.1) / f64::from(encoded.1);
        Ok(ScreenshotToActionTransform::new(
            scale_x, 0.0, 0.0, scale_y, 0.0, 0.0,
        )?)
    }
}

#[cfg(target_os = "linux")]
pub(crate) use native::*;
#[cfg(target_os = "linux")]
mod native {
    use anyhow::{bail, ensure, Context, Result};

    const MAX_LOGICAL_PIXELS: u64 = 64 * 1024 * 1024;

    pub(crate) fn valid_dimensions(width: u32, height: u32) -> bool {
        width > 0 && height > 0 && u64::from(width) * u64::from(height) <= MAX_LOGICAL_PIXELS
    }

    /// One output's logical rectangle in layout coordinates.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct FrameOutput {
        pub name: String,
        pub x: i32,
        pub y: i32,
        pub width: u32,
        pub height: u32,
    }

    /// The desktop action frame: the bounding box of every powered output
    /// (enabled and not in DPMS standby), in logical layout coordinates.
    /// Desktop-scope screenshots, sizes and actions all use this frame, with
    /// frame pixel (0, 0) at layout point (`x`, `y`). It is re-derived from the
    /// compositor on every call, so monitors turned on or off take effect
    /// immediately.
    #[derive(Clone, Debug, PartialEq)]
    pub struct DesktopFrame {
        pub x: i32,
        pub y: i32,
        pub width: u32,
        pub height: u32,
        /// Output scale reported with the frame: the largest scale among its
        /// outputs, so a single output reports its own scale.
        pub scale: f64,
        pub outputs: Vec<FrameOutput>,
    }

    impl DesktopFrame {
        pub fn to_layout(&self, x: i32, y: i32) -> (i32, i32) {
            (self.x.saturating_add(x), self.y.saturating_add(y))
        }

        pub fn layout_to_frame(&self, x: i32, y: i32) -> (i32, i32) {
            (x.saturating_sub(self.x), y.saturating_sub(self.y))
        }

        /// Whether a layout point lies on one of the frame's outputs. With
        /// several outputs the frame's bounding box can include gaps and outputs
        /// in standby, where the compositor would move the pointer to some other
        /// output edge instead of the point the caller saw.
        pub fn output_contains_layout(&self, x: i32, y: i32) -> bool {
            self.outputs.iter().any(|o| o.contains(x, y))
        }

        /// Move window geometry from layout coordinates into this frame, so it
        /// shares an origin with a screenshot of the frame. A window with no
        /// geometry (the compositor did not report one) has nothing to move.
        pub fn rebase_windows(&self, windows: &mut [crate::x11::WindowInfo]) {
            for window in windows.iter_mut().filter(|w| w.width > 0 && w.height > 0) {
                (window.x, window.y) = self.layout_to_frame(window.x, window.y);
            }
        }
    }

    impl FrameOutput {
        pub(crate) fn contains(&self, x: i32, y: i32) -> bool {
            (0..i64::from(self.width)).contains(&(i64::from(x) - i64::from(self.x)))
                && (0..i64::from(self.height)).contains(&(i64::from(y) - i64::from(self.y)))
        }
    }

    /// Bounding box of logical output rectangles, in layout coordinates.
    pub(crate) fn bounding_box(outputs: &[FrameOutput]) -> Result<(i32, i32, u32, u32)> {
        let min_x = outputs
            .iter()
            .map(|o| i64::from(o.x))
            .min()
            .context("no outputs")?;
        let min_y = outputs
            .iter()
            .map(|o| i64::from(o.y))
            .min()
            .context("no outputs")?;
        let max_x = outputs
            .iter()
            .map(|o| i64::from(o.x) + i64::from(o.width))
            .max()
            .context("no outputs")?;
        let max_y = outputs
            .iter()
            .map(|o| i64::from(o.y) + i64::from(o.height))
            .max()
            .context("no outputs")?;
        let width = u32::try_from(max_x - min_x)?;
        let height = u32::try_from(max_y - min_y)?;
        if !valid_dimensions(width, height) {
            bail!("invalid display dimensions: {width}x{height}");
        }
        Ok((i32::try_from(min_x)?, i32::try_from(min_y)?, width, height))
    }

    use super::space::{DesktopFramePx, Point};
    use crate::session::{self, Compositor};
    use crate::wayland::{hyprland, logical_layout, niri, umbriel_ipc};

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

        /// Window-local pixels survive translations, even between two outputs
        /// with the same buffer geometry. A new owner, size, scale or transform
        /// invalidates them. Unplaced windows conservatively include every mode.
        pub(crate) fn window_dimensions(
            &self,
            record: &crate::inventory::WindowRecord,
        ) -> Result<cua_driver_core::capture_runtime::NativeActionDimensions> {
            let owner = record.require_exact()?;
            ensure!(
                record.key.generation == self.generation,
                "window_identity_stale: layout is from another session"
            );
            let (width, height) = record.size.ok_or_else(|| {
                anyhow::anyhow!("geometry_unavailable: unknown window content size")
            })?;
            let mut hash = Sha256::new();
            hash.update(b"cua-linux-window-v1");
            hash.update(self.generation.to_le_bytes());
            hash.update(record.key.id.to_le_bytes());
            hash.update([record.provider as u8]);
            hash.update(owner.pid.to_le_bytes());
            hash.update(owner.start_time.to_le_bytes());
            hash.update(width.to_le_bytes());
            hash.update(height.to_le_bytes());
            hash.update(record.content_offset.0.to_le_bytes());
            hash.update(record.content_offset.1.to_le_bytes());
            let mut modes: Vec<_> = self
                .outputs
                .iter()
                .filter(|o| o.powered)
                .filter(|o| {
                    record.placement.is_none_or(|r| {
                        let a = &o.rect;
                        i64::from(r.x) < i64::from(a.x) + i64::from(a.width)
                            && i64::from(a.x) < i64::from(r.x) + i64::from(r.width)
                            && i64::from(r.y) < i64::from(a.y) + i64::from(a.height)
                            && i64::from(a.y) < i64::from(r.y) + i64::from(r.height)
                    })
                })
                .map(|o| (o.scale.to_bits(), o.transform))
                .collect();
            modes.sort_unstable();
            modes.dedup();
            for (scale, transform) in modes {
                hash.update(scale.to_le_bytes());
                hash.update(transform.to_le_bytes());
            }
            Ok(
                cua_driver_core::capture_runtime::NativeActionDimensions::stamped(
                    width,
                    height,
                    FrameStamp::from_digest(hash.finalize().into()),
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
            let (x,y)=self.frame.layout_to_frame(rect.x,rect.y);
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

    mod x11 {
        use super::{DesktopFrame, FrameOutput, LayoutSnapshot, Output, Provider};
        use anyhow::{ensure, Result};
        use x11rb::{
            connection::{Connection, RequestConnection},
            protocol::randr::{self, ConnectionExt},
            rust_connection::RustConnection,
        };

        pub(super) fn read() -> Result<LayoutSnapshot> {
            let (conn, index) = RustConnection::connect(None)
                .map_err(|e| anyhow::anyhow!("{e}{}", crate::no_display_hint()))?;
            let root = &conn.setup().roots[index];
            let width = u32::from(root.width_in_pixels);
            let height = u32::from(root.height_in_pixels);
            ensure!(
                width > 0 && height > 0,
                "X11 connected but reports a 0x0 root screen — no usable display geometry.{}",
                crate::no_display_hint()
            );
            let mut outputs = Vec::new();
            if conn
                .extension_information(randr::X11_EXTENSION_NAME)?
                .is_some()
            {
                let version = conn.randr_query_version(1, 3)?.reply()?;
                if (version.major_version, version.minor_version) >= (1, 3) {
                    let resources = conn
                        .randr_get_screen_resources_current(root.root)?
                        .reply()?;
                    for id in resources.outputs {
                        let output = conn
                            .randr_get_output_info(id, resources.config_timestamp)?
                            .reply()?;
                        ensure!(
                            output.status == randr::SetConfig::SUCCESS,
                            "layout_changed: X11 outputs changed"
                        );
                        if output.crtc == 0 {
                            continue;
                        }
                        let crtc = conn
                            .randr_get_crtc_info(output.crtc, resources.config_timestamp)?
                            .reply()?;
                        ensure!(
                            crtc.status == randr::SetConfig::SUCCESS,
                            "layout_changed: X11 mode changed"
                        );
                        if crtc.mode == 0 {
                            continue;
                        }
                        let rect = FrameOutput {
                            name: String::from_utf8_lossy(&output.name).into_owned(),
                            x: crtc.x.into(),
                            y: crtc.y.into(),
                            width: crtc.width.into(),
                            height: crtc.height.into(),
                        };
                        let mode = resources
                            .modes
                            .iter()
                            .find(|m| m.id == crtc.mode)
                            .map_or((rect.width, rect.height), |m| {
                                (m.width.into(), m.height.into())
                            });
                        outputs.push(Output {
                            rect,
                            scale: 1.0,
                            transform: u32::from(u16::from(crtc.rotation)),
                            powered: true,
                            mode,
                        });
                    }
                }
            }
            let provider = if outputs.is_empty() {
                outputs.push(Output {
                    rect: FrameOutput {
                        name: "X11".into(),
                        x: 0,
                        y: 0,
                        width,
                        height,
                    },
                    mode: (width, height),
                    transform: 0,
                    powered: true,
                    scale: 1.0,
                });
                Provider::XRoot
            } else {
                Provider::RandR
            };
            let frame = DesktopFrame {
                x: 0,
                y: 0,
                width,
                height,
                scale: 1.0,
                outputs: outputs.iter().map(|o| o.rect.clone()).collect(),
            };
            LayoutSnapshot::new(provider, frame, outputs)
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
                        assert_eq!(snapshot.frame.layout_to_frame(lx, ly), (x, y));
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

        #[test]
        fn window_stamp_follows_content_across_moves_but_not_scale_transform_or_owner_changes() {
            use crate::inventory::{Provider as Source, WindowRecord};
            let mut w = WindowRecord::new(
                session::current().generation,
                Source::Sway,
                crate::x11::WindowInfo {
                    xid: 8,
                    pid: Some(std::process::id()),
                    x: 5,
                    y: 10,
                    width: 70,
                    height: 50,
                    is_on_screen: true,
                    title: "name".into(),
                    app_name: "app".into(),
                    z_index: None,
                },
            );
            let mut second = output("B", 100, 0);
            let snapshot = layout(vec![output("A", 0, 0), second.clone()]);
            let original = snapshot.window_dimensions(&w).unwrap();
            use crate::layout::space::{Aimed, Point};
            let aimed = Aimed::local(&snapshot, &w, Point::new(0, 0)).unwrap();
            assert_eq!(aimed.xy(), (5, 10));
            aimed.check(&snapshot, Some(&w)).unwrap();
            assert!(Aimed::local(&snapshot, &w, Point::new(70, 0)).is_err());
            assert!(aimed.check(&snapshot, None).is_err());
            let swapped = layout(vec![output("B", 0, 0), output("A", 100, 0)]);
            assert!(aimed.check(&swapped, Some(&w)).is_err());
            w.placement.as_mut().unwrap().x = 115;
            assert!(aimed.check(&snapshot, Some(&w)).is_err());
            w.info.title = "new title".into();
            assert_eq!(original, snapshot.window_dimensions(&w).unwrap());
            second.transform = 2;
            assert_ne!(
                original,
                layout(vec![second.clone()]).window_dimensions(&w).unwrap()
            );
            second.transform = 0;
            second.scale = 2.0;
            assert_ne!(
                original,
                layout(vec![second]).window_dimensions(&w).unwrap()
            );
            w.key.id += 1;
            assert_ne!(original, snapshot.window_dimensions(&w).unwrap());
            w.owner.as_mut().unwrap().start_time += 1;
            assert!(snapshot.window_dimensions(&w).is_err());
        }
    }
}

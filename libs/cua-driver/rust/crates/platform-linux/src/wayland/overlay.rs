// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The Wayland overlay surface, on compositors with `zwlr_layer_shell_v1`.
//!
//! Each output that shows a cursor gets one transparent layer above
//! everything, with an empty input region and no keyboard. It covers the
//! output but holds a single pixel, stretched by `wp_viewporter`. A cursor is
//! a small subsurface of it, so moving one commits a new position and no
//! pixels, and a compositor that animates layers never animates a cursor.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use cua_driver_core::agent_cursor::OverlayUnavailableReason;
use cursor_overlay::{Display, Opened, OverlaySurface, SessionKey, SurfaceLost, Tile};
use wayland_client::protocol::{
    wl_buffer::{self, WlBuffer},
    wl_compositor::WlCompositor,
    wl_region::WlRegion,
    wl_shm::{Format, WlShm},
    wl_shm_pool::WlShmPool,
    wl_subcompositor::WlSubcompositor,
    wl_subsurface::WlSubsurface,
    wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, Proxy as _, QueueHandle};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer as Level, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

use super::connection::{client_state, ignore_events, Client, Global, Globals};
use super::logical_layout::{output_scale, track_outputs, Output, Outputs};
use super::shm::Buffer;

/// How long the compositor may take to answer. Commands never wait for it.
const ANSWER_WITHIN: Duration = Duration::from_secs(1);

/// The transparent parent of one output's cursors.
struct Layer {
    surface: WlSurface,
    role: ZwlrLayerSurfaceV1,
    viewport: Option<WpViewport>,
    /// The size the compositor asked for, and the one last attached.
    configured: Option<(u32, u32)>,
    attached: Option<(u32, u32)>,
    cursors: HashMap<SessionKey, Cursor>,
    order: Vec<SessionKey>,
}

struct Cursor {
    surface: WlSurface,
    place: WlSubsurface,
    /// The tile and its offset inside the buffer, in device pixels.
    shown: Option<(u64, (i32, i32))>,
}

impl Cursor {
    fn destroy(self) {
        self.place.destroy();
        self.surface.destroy();
    }
}

impl Layer {
    fn destroy(mut self) {
        self.cursors
            .drain()
            .for_each(|(_, cursor)| cursor.destroy());
        self.viewport.iter().for_each(WpViewport::destroy);
        self.role.destroy();
        self.surface.destroy();
    }
}

#[derive(Default)]
struct State {
    compositor: Option<WlCompositor>,
    subcompositor: Option<WlSubcompositor>,
    shm: Option<WlShm>,
    shell: Option<ZwlrLayerShellV1>,
    viewporter: Option<WpViewporter>,
    outputs: Outputs,
    layers: HashMap<u32, Layer>,
    /// Buffers the compositor may still read, until it releases them.
    held: HashMap<u32, Buffer>,
}

impl Globals for State {
    fn global(&mut self, global: Global<'_, Self>) {
        global.bind_to(&mut self.compositor, 6);
        global.bind_to(&mut self.subcompositor, 1);
        global.bind_to(&mut self.shm, 1);
        global.bind_to(&mut self.shell, 4);
        global.bind_to(&mut self.viewporter, 1);
        self.outputs.global(&global);
    }

    fn removed(&mut self, name: u32) {
        if let Some(layer) = self.layers.remove(&name) {
            layer.destroy();
        }
        self.outputs.removed(name);
    }
}

client_state!(State);
track_outputs!(State, outputs);
ignore_events!(State: WlCompositor, WlSubcompositor, WlSubsurface, WlShm, WlShmPool, WlSurface,
    WlRegion, WpViewporter, WpViewport, ZwlrLayerShellV1);

impl Dispatch<ZwlrLayerSurfaceV1, u32> for State {
    fn event(
        state: &mut Self,
        role: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        output: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                role.ack_configure(serial);
                if let Some(layer) = state.layers.get_mut(output) {
                    layer.configured = Some((width, height));
                }
            }
            // The next frame makes a new one if the output is still there.
            zwlr_layer_surface_v1::Event::Closed => {
                if let Some(layer) = state.layers.remove(output) {
                    layer.destroy();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlBuffer, ()> for State {
    fn event(
        state: &mut Self,
        buffer: &WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_buffer::Event::Release) {
            state.held.remove(&buffer.id().protocol_id());
        }
    }
}

/// `output` in the layout that cursor positions use. The buffer scale is a
/// whole number, so a fractional output gets its next larger one.
fn display(output: &Output) -> Display {
    let scale = output_scale(&output.rect).ceil();
    Display {
        x: f64::from(output.rect.x),
        y: f64::from(output.rect.y),
        width: f64::from(output.rect.width),
        height: f64::from(output.rect.height),
        scale,
        pixels_per_unit: scale,
    }
}

/// Where a tile goes on an output that starts at `start`: the surface's whole
/// logical position, and the device pixels the artwork is moved inside it.
fn split(at: f64, start: f64, scale: i32) -> (i32, i32) {
    let pixels = ((at - start) * f64::from(scale)).round() as i32;
    (pixels.div_euclid(scale), pixels.rem_euclid(scale))
}

impl State {
    fn bound(&self) -> anyhow::Result<(&WlCompositor, &WlSubcompositor, &WlShm)> {
        Ok((
            self.compositor.as_ref().context("no wl_compositor")?,
            self.subcompositor.as_ref().context("no wl_subcompositor")?,
            self.shm.as_ref().context("no wl_shm")?,
        ))
    }

    /// A surface that never takes input.
    fn surface(&self, qh: &QueueHandle<Self>) -> anyhow::Result<WlSurface> {
        let (compositor, ..) = self.bound()?;
        let surface = compositor.create_surface(qh, ());
        let nowhere = compositor.create_region(qh, ());
        surface.set_input_region(Some(&nowhere));
        nowhere.destroy();
        Ok(surface)
    }

    fn open_layer(&mut self, index: usize, qh: &QueueHandle<Self>) -> anyhow::Result<()> {
        let surface = self.surface(qh)?;
        let output = &self.outputs.all[index];
        let shell = self.shell.as_ref().context("no zwlr_layer_shell_v1")?;
        let role = shell.get_layer_surface(
            &surface,
            Some(&output.object),
            Level::Overlay,
            "cua-agent-cursor".into(),
            qh,
            output.id,
        );
        role.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        role.set_exclusive_zone(-1);
        role.set_keyboard_interactivity(KeyboardInteractivity::None);
        let viewporter = self.viewporter.as_ref();
        let layer = Layer {
            viewport: viewporter.map(|viewporter| viewporter.get_viewport(&surface, qh, ())),
            surface,
            role,
            configured: None,
            attached: None,
            cursors: HashMap::new(),
            order: Vec::new(),
        };
        // The answer to this empty commit is the layer's size.
        layer.surface.commit();
        self.layers.insert(output.id, layer);
        Ok(())
    }

    /// Give the layer of `output` one transparent pixel over its whole size.
    fn attach_layer(&mut self, output: u32, qh: &QueueHandle<Self>) -> anyhow::Result<()> {
        let (_, _, shm) = self.bound()?;
        let Some(layer) = self.layers.get(&output) else {
            return Ok(());
        };
        let Some((width, height)) = layer
            .configured
            .filter(|_| layer.configured != layer.attached)
        else {
            return Ok(());
        };
        let (across, down) = if layer.viewport.is_some() {
            (1, 1)
        } else {
            (width, height)
        };
        let buffer = Buffer::create(shm, qh, (Format::Argb8888, across, down, across * 4))?;
        layer.surface.attach(Some(&buffer.object), 0, 0);
        layer.surface.damage(0, 0, i32::MAX, i32::MAX);
        if let Some(viewport) = &layer.viewport {
            viewport.set_destination(width as i32, height as i32);
        }
        self.held.insert(buffer.object.id().protocol_id(), buffer);
        if let Some(layer) = self.layers.get_mut(&output) {
            layer.attached = layer.configured;
        }
        Ok(())
    }

    /// Show `tile` on the layer of `output`, which starts at `start`.
    fn place(
        &mut self,
        output: u32,
        start: (f64, f64),
        tile: &Tile,
        qh: &QueueHandle<Self>,
    ) -> anyhow::Result<()> {
        let scale = tile.scale as i32;
        let (x, inset_x) = split(tile.x, start.0, scale);
        let (y, inset_y) = split(tile.y, start.1, scale);
        let look = (tile.serial, (inset_x, inset_y));

        let Some(mut layer) = self.layers.remove(&output) else {
            return Ok(());
        };
        let cursor = match layer.cursors.remove(&tile.session) {
            Some(cursor) => Ok(cursor),
            None => self.cursor(&layer, qh),
        };
        let drawn = cursor.and_then(|mut cursor| {
            cursor.place.set_position(x, y);
            if cursor.shown != Some(look) {
                let buffer = self.buffer(tile, look.1, scale as u32, qh)?;
                cursor.surface.attach(Some(&buffer.object), 0, 0);
                cursor.surface.set_buffer_scale(scale);
                cursor.surface.damage(0, 0, i32::MAX, i32::MAX);
                cursor.surface.commit();
                self.held.insert(buffer.object.id().protocol_id(), buffer);
                cursor.shown = Some(look);
            }
            layer.cursors.insert(tile.session.clone(), cursor);
            Ok(())
        });
        self.layers.insert(output, layer);
        drawn
    }

    fn cursor(&self, layer: &Layer, qh: &QueueHandle<Self>) -> anyhow::Result<Cursor> {
        let (_, subcompositor, _) = self.bound()?;
        let surface = self.surface(qh)?;
        Ok(Cursor {
            place: subcompositor.get_subsurface(&surface, &layer.surface, qh, ()),
            surface,
            shown: None,
        })
    }

    /// The tile's pixels, `inset` device pixels into a buffer whose size is a
    /// multiple of `scale`, as the protocol requires.
    fn buffer(
        &self,
        tile: &Tile,
        inset: (i32, i32),
        scale: u32,
        qh: &QueueHandle<Self>,
    ) -> anyhow::Result<Buffer> {
        let (_, _, shm) = self.bound()?;
        let (inset_x, inset_y) = (inset.0 as u32, inset.1 as u32);
        let width = (tile.width + inset_x).next_multiple_of(scale);
        let height = (tile.height + inset_y).next_multiple_of(scale);
        let buffer = Buffer::create(shm, qh, (Format::Argb8888, width, height, width * 4))?;
        buffer.paint_tile(&mut tile.pixels.to_vec(), inset_x, inset_y, tile.width)?;
        Ok(buffer)
    }
}

pub(crate) struct LayerSurface {
    client: Client<State>,
}

impl LayerSurface {
    pub(crate) fn open() -> Opened {
        let connection =
            Connection::connect_to_env().map_err(|_| OverlayUnavailableReason::NoDisplay)?;
        let deadline = Instant::now() + ANSWER_WITHIN;
        let client = Client::open(connection, State::default(), Some(deadline));
        let client = client.map_err(|error| {
            tracing::warn!("cursor overlay: the compositor did not answer: {error:#}");
            OverlayUnavailableReason::InitializationFailed
        })?;
        if client.state.bound().is_err() || client.state.shell.is_none() {
            return Err(OverlayUnavailableReason::UnsupportedCompositor);
        }
        if client.state.outputs.all.is_empty() {
            return Err(OverlayUnavailableReason::NoDisplay);
        }
        Ok(Box::new(Self { client }))
    }

    /// Wait until the compositor has applied every request so far.
    fn settle(&mut self) -> anyhow::Result<()> {
        self.client.roundtrip(Some(Instant::now() + ANSWER_WITHIN))
    }

    fn sync(&mut self) -> anyhow::Result<Vec<Display>> {
        // A new output is announced in the first and measured in the second.
        self.settle()?;
        let qh = self.client.qh();
        let outputs = &mut self.client.state.outputs;
        outputs
            .ask_logical(&qh)
            .context("no zxdg_output_manager_v1")?;
        self.settle()?;
        let outputs = self.client.state.outputs.all.iter();
        Ok(outputs
            .filter(|output| output.rect.width > 0)
            .map(display)
            .collect())
    }

    fn draw(&mut self, tiles: &[Tile]) -> anyhow::Result<()> {
        let qh = self.client.qh();
        let state = &mut self.client.state;
        let mut shown = Vec::new();
        for (index, output) in state.outputs.all.iter().enumerate() {
            let display = display(output);
            let here: Vec<&Tile> = tiles.iter().filter(|tile| display.shows(tile)).collect();
            shown.push((index, output.id, display, here));
        }
        let missing: Vec<usize> = shown
            .iter()
            .filter(|(_, id, _, here)| !here.is_empty() && !state.layers.contains_key(id))
            .map(|(index, ..)| *index)
            .collect();
        for index in &missing {
            state.open_layer(*index, &qh)?;
        }
        if !missing.is_empty() {
            self.settle()?;
        }

        let state = &mut self.client.state;
        for (_, output, display, here) in shown {
            state.attach_layer(output, &qh)?;
            for tile in &here {
                state.place(output, (display.x, display.y), tile, &qh)?;
            }
            let Some(layer) = state.layers.get_mut(&output) else {
                continue;
            };
            let order: Vec<SessionKey> = here.iter().map(|tile| tile.session.clone()).collect();
            let gone: Vec<SessionKey> = layer
                .cursors
                .keys()
                .filter(|key| !order.contains(key))
                .cloned()
                .collect();
            for cursor in gone.iter().filter_map(|key| layer.cursors.remove(key)) {
                cursor.destroy();
            }
            if layer.order != order {
                let mut below = &layer.surface;
                for cursor in order.iter().filter_map(|key| layer.cursors.get(key)) {
                    cursor.place.place_above(below);
                    below = &cursor.surface;
                }
                layer.order = order;
            }
            // Applies the positions, stacking and pixels of all its cursors.
            layer.surface.commit();
        }
        self.settle()
    }
}

impl OverlaySurface for LayerSurface {
    fn sync_displays(&mut self) -> Result<Vec<Display>, SurfaceLost> {
        self.sync().map_err(lost)
    }

    fn present(&mut self, tiles: &[Tile]) -> Result<(), SurfaceLost> {
        self.draw(tiles).map_err(lost)
    }

    /// Layers and subsurfaces are in no window list and have no global id.
    fn excluded_window_ids(&self) -> Vec<u64> {
        Vec::new()
    }
}

fn lost(error: anyhow::Error) -> SurfaceLost {
    SurfaceLost(format!("Wayland compositor: {error:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tile_keeps_its_device_pixel_on_a_scaled_output() {
        // Half a logical pixel at scale 2 is one device pixel of inset.
        assert_eq!(split(100.5, 0.0, 2), (100, 1));
        assert_eq!(split(100.0, 0.0, 2), (100, 0));
        assert_eq!(split(30.0, 0.0, 1), (30, 0));
        // An output left of the origin, and a tile over its left edge.
        assert_eq!(split(-1900.0, -1920.0, 1), (20, 0));
        assert_eq!(split(-3.5, 0.0, 2), (-4, 1));
    }

    #[test]
    fn a_missing_compositor_is_no_display_instead_of_a_hang() {
        // `connect_to_env` reads the environment, which tests share: only
        // assert when this run has no compositor of its own.
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            assert!(matches!(
                LayerSurface::open(),
                Err(OverlayUnavailableReason::NoDisplay)
            ));
        }
    }
}

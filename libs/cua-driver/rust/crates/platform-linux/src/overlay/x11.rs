// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The X11 overlay surface: one small override-redirect window per cursor.
//!
//! A window's artwork is its background pixmap, so the server repaints it
//! without the Driver after an Expose. Under a compositing manager the window
//! is ARGB and blends. Without one the server ignores alpha, so the window
//! takes the root visual and its bounding shape is the artwork's silhouette. The
//! windows are replaced as soon as a compositing manager starts or stops.
//!
//! A hidden window keeps an empty bounding shape instead of being unmapped:
//! managers fade a window they see unmap, and a capture would read the fade.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use cua_driver_core::agent_cursor::OverlayUnavailableReason;
use cursor_overlay::{
    Display, Opened, OverlaySurface, SessionKey, SurfaceLost, Tile, OVERLAY, RESTACK_EVERY,
};
use x11rb::connection::Connection as _;
use x11rb::cookie::VoidCookie;
use x11rb::errors::{ConnectionError, ReplyError, ReplyOrIdError};
use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClipOrdering, Colormap, ColormapAlloc,
    ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, ImageFormat, PropMode,
    Rectangle, StackMode, VisualClass, Visualid, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

type Result<T> = std::result::Result<T, ReplyOrIdError>;

/// `resource_id_base << 32 | resource_id_mask` of the overlay's connection,
/// which the server gives to no other client while it is open. 0 without one.
static CLIENT: AtomicU64 = AtomicU64::new(0);

/// Whether the overlay's connection created `window`.
pub(crate) fn owns(window: Window) -> bool {
    let client = CLIENT.load(Ordering::Acquire);
    let (base, mask) = ((client >> 32) as u32, client as u32);
    client != 0 && window & !mask == base
}

/// The visual the cursor windows use.
#[derive(Clone, Copy)]
struct Look {
    /// A compositing manager blends our alpha.
    blended: bool,
    depth: u8,
    visual: Visualid,
    colormap: Colormap,
}

#[derive(Clone, Copy, PartialEq)]
struct Shown {
    serial: u64,
    origin: (i32, i32),
}

struct CursorWindow {
    id: Window,
    /// `None` while its bounding shape is empty.
    shown: Option<Shown>,
}

pub(crate) struct X11Surface {
    conn: RustConnection,
    screen: usize,
    root: Window,
    scale: f64,
    composited: bool,
    look: Look,
    windows: HashMap<SessionKey, CursorWindow>,
    /// Hidden windows for the next new cursor.
    spare: Vec<CursorWindow>,
    /// Which windows were stacked where, and when.
    stacked: (Vec<(Window, Option<u64>)>, Instant),
}

impl X11Surface {
    pub(crate) fn open() -> Opened {
        let (conn, screen) = x11rb::connect(None).map_err(|error| {
            tracing::warn!("cursor overlay: cannot connect to the X server: {error}");
            OverlayUnavailableReason::NoDisplay
        })?;
        let setup = conn.setup();
        CLIENT.store(
            u64::from(setup.resource_id_base) << 32 | u64::from(setup.resource_id_mask),
            Ordering::Release,
        );
        let root = setup.roots[screen].root;
        let scale = desktop_scale(&conn);
        // Before the first look, so no change is missed in between.
        if let Err(error) = watch_compositor() {
            // Commands still look at it, though not each one.
            tracing::warn!("cursor overlay: cannot watch the compositing manager: {error}");
        }
        let (composited, look) = composited(&conn, screen)
            .and_then(|composited| Ok((composited, look(&conn, screen, composited)?)))
            .map_err(|error| {
                tracing::warn!("cursor overlay: no usable X11 visual: {error}");
                OverlayUnavailableReason::InitializationFailed
            })?;
        Ok(Box::new(Self {
            conn,
            screen,
            root,
            scale,
            composited,
            look,
            windows: HashMap::new(),
            spare: Vec::new(),
            stacked: (Vec::new(), Instant::now()),
        }))
    }

    /// A mapped window with no shape: nothing to see and nothing to click.
    fn create_window(&self) -> Result<CursorWindow> {
        let id = self.conn.generate_id()?;
        let attributes = CreateWindowAux::new()
            .background_pixel(0)
            .border_pixel(0)
            .colormap(self.look.colormap)
            // The window manager leaves it alone: no frame, no focus.
            .override_redirect(1);
        self.conn.create_window(
            self.look.depth,
            id,
            self.root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            self.look.visual,
            &attributes,
        )?;
        self.conn.change_property8(
            PropMode::REPLACE,
            id,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            super::X11_TITLE.as_bytes(),
        )?;
        // Checked: a window that still takes clicks must never be mapped.
        self.set_shape(id, SK::INPUT, &[])?.check()?;
        self.set_shape(id, SK::BOUNDING, &[])?.check()?;
        self.conn.map_window(id)?;
        Ok(CursorWindow { id, shown: None })
    }

    fn set_shape(
        &self,
        window: Window,
        kind: SK,
        shape: &[Rectangle],
    ) -> std::result::Result<VoidCookie<'_, RustConnection>, ConnectionError> {
        self.conn
            .shape_rectangles(SO::SET, kind, ClipOrdering::UNSORTED, window, 0, 0, shape)
    }

    fn hide(&self, window: &mut CursorWindow) -> Result<()> {
        if window.shown.take().is_some() {
            self.set_shape(window.id, SK::BOUNDING, &[])?;
        }
        Ok(())
    }

    /// Make `tile` the window's artwork and silhouette.
    fn paint(&self, window: Window, tile: &Tile) -> Result<()> {
        let (width, height) = (tile.width as u16, tile.height as u16);
        let pixels = if self.look.blended {
            tile.bgra()
        } else {
            opaque_bgrx(&tile.pixels)
        };
        let (pixmap, gc) = (self.conn.generate_id()?, self.conn.generate_id()?);
        self.conn
            .create_pixmap(self.look.depth, pixmap, window, width, height)?;
        self.conn.create_gc(gc, pixmap, &CreateGCAux::new())?;
        let format = ImageFormat::Z_PIXMAP;
        self.conn.put_image(
            format,
            pixmap,
            gc,
            width,
            height,
            0,
            0,
            0,
            self.look.depth,
            &pixels,
        )?;
        let background = ChangeWindowAttributesAux::new().background_pixmap(pixmap);
        self.conn.change_window_attributes(window, &background)?;
        self.conn.free_gc(gc)?;
        // The window keeps the pixels until its next background.
        self.conn.free_pixmap(pixmap)?;
        let size = ConfigureWindowAux::new()
            .width(u32::from(width))
            .height(u32::from(height));
        self.conn.configure_window(window, &size)?;
        self.conn.clear_area(false, window, 0, 0, 0, 0)?;
        if self.look.blended {
            self.conn
                .shape_mask(SO::SET, SK::BOUNDING, window, 0, 0, x11rb::NONE)?;
        } else {
            let silhouette = silhouette(&tile.pixels, tile.width as usize);
            self.set_shape(window, SK::BOUNDING, &silhouette)?;
        }
        Ok(())
    }

    fn show(&mut self, tile: &Tile) -> Result<Window> {
        let mut window = match self.windows.remove(&tile.session) {
            Some(window) => window,
            None => match self.spare.pop() {
                Some(window) => window,
                None => self.create_window()?,
            },
        };
        let next = Shown {
            serial: tile.serial,
            origin: tile.origin(),
        };
        // Move first: a hidden window has no old pixels to show there.
        if window.shown.map(|shown| shown.origin) != Some(next.origin) {
            let to = ConfigureWindowAux::new().x(next.origin.0).y(next.origin.1);
            self.conn.configure_window(window.id, &to)?;
        }
        if window.shown.map(|shown| shown.serial) != Some(next.serial) {
            self.paint(window.id, tile)?;
        }
        window.shown = Some(next);
        let id = window.id;
        self.windows.insert(tile.session.clone(), window);
        Ok(id)
    }

    /// Stack `order`, bottom first, each window directly above its pin.
    fn restack(&mut self, order: Vec<(Window, Option<u64>)>) -> Result<()> {
        let (stacked, at) = &self.stacked;
        if *stacked == order && at.elapsed() < RESTACK_EVERY {
            return Ok(());
        }
        // Several cursors over one window stack on each other, not swapped.
        let mut above: HashMap<u64, Window> = HashMap::new();
        for (window, pin) in &order {
            let sibling = match pin {
                Some(pin) => match above.get(pin) {
                    Some(cursor) => Some(*cursor),
                    None => root_child(&self.conn, self.root, *pin as u32)?,
                },
                None => None,
            };
            let mut place = ConfigureWindowAux::new().stack_mode(StackMode::ABOVE);
            place.sibling = sibling;
            self.conn.configure_window(*window, &place)?;
            if let Some(pin) = pin {
                above.insert(*pin, *window);
            }
        }
        self.stacked = (order, Instant::now());
        Ok(())
    }

    fn sync(&mut self) -> Result<Display> {
        let composited = composited(&self.conn, self.screen)?;
        if composited != self.composited {
            for window in self
                .windows
                .drain()
                .map(|(_, w)| w)
                .chain(self.spare.drain(..))
            {
                self.conn.destroy_window(window.id)?;
            }
            if self.look.blended {
                self.conn.free_colormap(self.look.colormap)?;
            }
            self.look = look(&self.conn, self.screen, composited)?;
            self.composited = composited;
            self.stacked.0.clear();
        }
        let root = self.conn.get_geometry(self.root)?.reply()?;
        Ok(Display {
            x: 0.0,
            y: 0.0,
            width: f64::from(root.width),
            height: f64::from(root.height),
            scale: self.scale,
            pixels_per_unit: 1.0,
        })
    }

    fn draw(&mut self, tiles: &[Tile]) -> Result<()> {
        // Errors of earlier requests, such as a pin that closed meanwhile.
        while self.conn.poll_for_event()?.is_some() {}
        let absent = |key: &SessionKey| !tiles.iter().any(|tile| tile.session == *key);
        let gone: Vec<SessionKey> = self
            .windows
            .keys()
            .filter(|key| absent(key))
            .cloned()
            .collect();
        for mut window in gone
            .iter()
            .filter_map(|key| self.windows.remove(key))
            .collect::<Vec<_>>()
        {
            self.hide(&mut window)?;
            self.spare.push(window);
        }
        let mut order = Vec::with_capacity(tiles.len());
        for tile in tiles {
            order.push((self.show(tile)?, tile.pin));
        }
        self.restack(order)?;
        self.conn.flush()?;
        if !gone.is_empty() {
            // Nothing is hidden before the server says so.
            self.conn.sync()?;
        }
        Ok(())
    }
}

impl OverlaySurface for X11Surface {
    fn sync_displays(&mut self) -> std::result::Result<Vec<Display>, SurfaceLost> {
        self.sync().map(|display| vec![display]).map_err(lost)
    }

    fn present(&mut self, tiles: &[Tile]) -> std::result::Result<(), SurfaceLost> {
        self.draw(tiles).map_err(lost)
    }

    fn excluded_window_ids(&self) -> Vec<u64> {
        let windows = self.windows.values().chain(&self.spare);
        windows.map(|window| u64::from(window.id)).collect()
    }
}

impl Drop for X11Surface {
    fn drop(&mut self) {
        CLIENT.store(0, Ordering::Release);
    }
}

fn lost(error: ReplyOrIdError) -> SurfaceLost {
    SurfaceLost(format!("X server: {error}"))
}

/// The scale the desktop asks applications to draw at.
fn desktop_scale(conn: &RustConnection) -> f64 {
    x11rb::resource_manager::new_from_default(conn)
        .ok()
        .and_then(|resources| resources.get_value::<f64>("Xft.dpi", "").ok().flatten())
        .map_or(1.0, |dpi| dpi / 96.0)
}

/// The selection the compositing manager of screen `number` owns.
fn compositor_selection(conn: &RustConnection, number: usize) -> Result<Atom> {
    let name = format!("_NET_WM_CM_S{number}");
    Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
}

/// Whether a compositing manager runs on screen `number`.
fn composited(conn: &RustConnection, number: usize) -> Result<bool> {
    let manager = compositor_selection(conn, number)?;
    let owner = conn.get_selection_owner(manager)?.reply()?.owner;
    Ok(owner != x11rb::NONE)
}

/// Have the host replace the cursor windows when a compositing manager starts
/// or stops. A resting cursor would otherwise keep the wrong visual, which
/// shows as a black box, until its next move. One blocked thread watches per
/// process, on a connection of its own, and ends with that connection.
fn watch_compositor() -> anyhow::Result<()> {
    static WATCHED: AtomicBool = AtomicBool::new(false);
    struct Watch(RustConnection);
    impl Drop for Watch {
        fn drop(&mut self) {
            WATCHED.store(false, Ordering::Release);
        }
    }

    if WATCHED.load(Ordering::Acquire) {
        return Ok(());
    }
    let (conn, screen) = x11rb::connect(None)?;
    conn.xfixes_query_version(1, 0)?.reply()?;
    let root = conn.setup().roots[screen].root;
    let changes = SelectionEventMask::SET_SELECTION_OWNER
        | SelectionEventMask::SELECTION_WINDOW_DESTROY
        | SelectionEventMask::SELECTION_CLIENT_CLOSE;
    conn.xfixes_select_selection_input(root, compositor_selection(&conn, screen)?, changes)?
        .check()?;
    WATCHED.store(true, Ordering::Release);
    let watch = Watch(conn);
    std::thread::Builder::new()
        .name("cua-overlay-x11".into())
        .spawn(move || {
            while let Ok(event) = watch.0.wait_for_event() {
                if matches!(event, Event::XfixesSelectionNotify(_)) {
                    OVERLAY.displays_changed();
                }
            }
        })?;
    Ok(())
}

/// ARGB when a compositing manager will blend it, else the root's visual.
/// Some servers without one accept ARGB windows but show them as black.
fn look(conn: &RustConnection, number: usize, composited: bool) -> Result<Look> {
    let screen = &conn.setup().roots[number];
    let argb = screen
        .allowed_depths
        .iter()
        .filter(|depth| composited && depth.depth == 32)
        .flat_map(|depth| &depth.visuals)
        .find(|visual| visual.class == VisualClass::TRUE_COLOR);
    if let Some(visual) = argb {
        let colormap = conn.generate_id()?;
        conn.create_colormap(ColormapAlloc::NONE, colormap, screen.root, visual.visual_id)?;
        return Ok(Look {
            blended: true,
            depth: 32,
            visual: visual.visual_id,
            colormap,
        });
    }
    if screen.root_depth != 24 {
        return Err(ConnectionError::UnsupportedExtension.into());
    }
    Ok(Look {
        blended: false,
        depth: screen.root_depth,
        visual: screen.root_visual,
        colormap: screen.default_colormap,
    })
}

/// The top-level window that holds `window`'s place in the stacking order: a
/// reparenting manager puts a client inside its own frame, and only siblings
/// can be stacked on. `None` when `window` is gone.
fn root_child(conn: &RustConnection, root: Window, window: Window) -> Result<Option<Window>> {
    let mut current = window;
    // No window manager nests frames deeper than this.
    for _ in 0..32 {
        let tree = match conn.query_tree(current)?.reply() {
            Ok(tree) => tree,
            Err(ReplyError::X11Error(_)) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if tree.parent == root {
            return Ok(Some(current));
        }
        if tree.parent == x11rb::NONE {
            return Ok(None);
        }
        current = tree.parent;
    }
    Ok(None)
}

/// Alpha from which a pixel is part of the cursor when nothing blends it.
const SOLID: u8 = 128;

/// What an unblended window shows for a premultiplied RGBA pixel.
pub(crate) fn solid(pixel: &[u8]) -> Option<[u8; 3]> {
    let alpha = pixel[3];
    (alpha >= SOLID)
        .then(|| [0, 1, 2].map(|i| (u16::from(pixel[i]) * 255 / u16::from(alpha)).min(255) as u8))
}

fn opaque_bgrx(rgba: &[u8]) -> Vec<u8> {
    rgba.chunks_exact(4)
        .flat_map(|pixel| {
            let [r, g, b] = solid(pixel).unwrap_or_default();
            [b, g, r, 0]
        })
        .collect()
}

/// The solid pixels as one rectangle per horizontal run.
fn silhouette(rgba: &[u8], width: usize) -> Vec<Rectangle> {
    let mut runs = Vec::new();
    for (y, row) in rgba.chunks_exact(width * 4).enumerate() {
        let mut start = None;
        for x in 0..=width {
            let is_solid = x < width && row[x * 4 + 3] >= SOLID;
            match (is_solid, start) {
                (true, None) => start = Some(x),
                (false, Some(from)) => {
                    runs.push(Rectangle {
                        x: from as i16,
                        y: y as i16,
                        width: (x - from) as u16,
                        height: 1,
                    });
                    start = None;
                }
                _ => {}
            }
        }
    }
    runs
}

#[cfg(test)]
mod tests;

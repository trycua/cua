// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Layer 3: the process's one overlay.
//!
//! Tools change the cursors in place and wake the host thread, so a command
//! never waits for a frame and the next read already sees it. The thread
//! animates while something moves and then parks in `recv()`: a resting
//! overlay has no timer except one deadline for the idle fade.
//!
//! Each OS supplies an [`OverlaySurface`]. It is opened when the first cursor
//! is shown or a tool asks whether the overlay works, so starting the driver
//! never waits for a display.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use cua_driver_contract::CursorAction;
use cua_driver_core::agent_cursor::{
    overlay_suppressed, OverlayHostState, OverlayHostTracker, OverlayUnavailableReason,
    DEFAULT_OVERLAY_STARTUP_TIMEOUT,
};
use cua_driver_core::cursor_events::{install_cursor_event_sink, CursorEvent};
use cua_driver_core::session;

use crate::art::Atlas;
use crate::raster::{rasterize, sane_scale, session_fill, Look, Pose, Raster, Tile};
use crate::settings::{self, BadgeMode};
use crate::state::{Activity, AgentCursorState, CursorState, Cursors, Light};
use crate::{CursorConfig, OverlayCommand, SessionKey};

const FRAME: Duration = Duration::from_micros(16_667);
/// Other apps raise windows at any time. Under commands that arrive faster than
/// this a surface leaves its windows where they are in the stack.
pub const RESTACK_EVERY: Duration = Duration::from_millis(100);
/// A window can open or come up over the cursor just after the action that moved
/// it, and a surface may have skipped the last restack. Present this often after
/// the last command, each late enough to restack, then park.
const RESTACKS: u8 = 3;
const RESTACK_AFTER: Duration = RESTACK_EVERY.saturating_mul(2);
/// How stale the display layout may be when a command arrives.
const RESYNC_AFTER: Duration = Duration::from_millis(500);

/// One monitor, from the platform's existing display layer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Display {
    /// Bounds in the platform's screen units, the units of cursor positions.
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    /// Device pixels per logical point: how large the artwork is drawn.
    pub scale: f64,
    /// Device pixels per screen unit. It equals `scale` where the platform
    /// counts in points, and is 1 where it counts in pixels.
    pub pixels_per_unit: f64,
}

impl Display {
    fn distance(&self, (x, y): (f64, f64)) -> f64 {
        let outside =
            |at: f64, start: f64, size: f64| (start - at).max(at - (start + size)).max(0.0);
        // Half-open, so a point on a seam belongs to the display it enters.
        let seam = |at: f64, end: f64| if at >= end { f64::MIN_POSITIVE } else { 0.0 };
        outside(x, self.x, self.width).hypot(outside(y, self.y, self.height))
            + seam(x, self.x + self.width)
            + seam(y, self.y + self.height)
    }

    /// Whether any of `tile` is on this display.
    pub fn shows(&self, tile: &Tile) -> bool {
        let (width, height) = (
            f64::from(tile.width) / tile.scale,
            f64::from(tile.height) / tile.scale,
        );
        tile.x < self.x + self.width
            && tile.y < self.y + self.height
            && tile.x + width > self.x
            && tile.y + height > self.y
    }
}

/// The surface lost its display connection.
#[derive(Debug)]
pub struct SurfaceLost(pub String);

/// What an OS has to provide. Every window it creates is click-through, never
/// takes focus and never appears in a window list. All calls come from the
/// host thread.
pub trait OverlaySurface {
    /// The displays as they are now.
    fn sync_displays(&mut self) -> Result<Vec<Display>, SurfaceLost>;

    /// Show exactly these cursors, bottom first, above their pinned windows.
    /// A surface that shares one window between cursors follows the last one.
    /// An empty list leaves nothing on screen once it returns.
    /// Tiles whose `serial` was already presented only move.
    fn present(&mut self, tiles: &[Tile]) -> Result<(), SurfaceLost>;

    /// Native ids of the windows this surface owns now, for capture filters,
    /// window lists and focus guards to leave out.
    fn excluded_window_ids(&self) -> Vec<u64>;

    /// Whether the user asked the system for less motion, now. A platform
    /// whose setting the driver cannot read says no.
    fn prefers_reduced_motion(&self) -> bool {
        false
    }
}

/// A surface that shows nothing, for tests that need a working overlay.
#[doc(hidden)]
pub struct Blank;

impl Blank {
    pub fn open() -> Opened {
        Ok(Box::new(Self))
    }
}

impl OverlaySurface for Blank {
    fn sync_displays(&mut self) -> Result<Vec<Display>, SurfaceLost> {
        Ok(Vec::new())
    }

    fn present(&mut self, _: &[Tile]) -> Result<(), SurfaceLost> {
        Ok(())
    }

    fn excluded_window_ids(&self) -> Vec<u64> {
        Vec::new()
    }
}

pub type Opened = Result<Box<dyn OverlaySurface>, OverlayUnavailableReason>;

enum Control {
    /// The cursors changed.
    Wake,
    /// Open the surface now, so a tool can report whether it works.
    Open,
    /// Take every cursor off the screen until `Reveal`.
    Conceal(Sender<Result<Vec<Tile>, String>>),
    Reveal,
}

struct Model {
    config: CursorConfig,
    cursors: Cursors,
    /// The time the cursors were last stepped to.
    at: Instant,
}

impl Model {
    fn step(&mut self) -> Activity {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.at);
        self.at = now;
        self.cursors.step(elapsed.as_secs_f64())
    }
}

/// The overlay of this process. Tools use it from any thread.
pub struct OverlayHost {
    model: Mutex<Option<Model>>,
    control: OnceLock<Sender<Control>>,
    /// A tool asked for the surface, maybe before there was a thread to ask.
    open_requested: AtomicBool,
    waking: AtomicBool,
    /// The display layout is out of date.
    moved_displays: AtomicBool,
    state: OverlayHostTracker,
    windows: Mutex<Vec<u64>>,
    shown: AtomicBool,
    frames: AtomicU64,
    /// The host thread waits with no frame due.
    #[cfg(test)]
    parked: AtomicBool,
}

pub static OVERLAY: OverlayHost = OverlayHost::new();

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether `key` may draw a cursor. The viewer of a human-origin session is
/// the one pointing, so an agent cursor there would only shadow them.
pub fn draws_cursor(key: &str) -> bool {
    !key.is_empty() && !overlay_suppressed(key)
}

/// Why `key`'s cursor cannot be turned on or off, if it cannot.
fn controllable(key: &str) -> Result<(), OverlayUnavailableReason> {
    if key.is_empty() {
        Err(OverlayUnavailableReason::NotEnabledByHost)
    } else if overlay_suppressed(key) {
        Err(OverlayUnavailableReason::SuppressedForSession)
    } else {
        Ok(())
    }
}

impl OverlayHost {
    pub const fn new() -> Self {
        Self {
            model: Mutex::new(None),
            control: OnceLock::new(),
            open_requested: AtomicBool::new(false),
            waking: AtomicBool::new(false),
            moved_displays: AtomicBool::new(false),
            state: OverlayHostTracker::new(),
            windows: Mutex::new(Vec::new()),
            shown: AtomicBool::new(false),
            frames: AtomicU64::new(0),
            #[cfg(test)]
            parked: AtomicBool::new(false),
        }
    }

    /// Accept commands from now on. Drawing begins with [`Self::start`].
    pub fn init(&'static self, config: CursorConfig) {
        let mut model = lock(&self.model);
        if model.is_none() {
            *model = Some(Model {
                cursors: Cursors::new(config.reduced_motion.applies(false), config.idle_hide_ms),
                config,
                at: Instant::now(),
            });
        }
        drop(model);
        install_cursor_event_sink(Arc::new(move |event| self.on_event(event)));
    }

    /// Run the host thread, unless the overlay is off or already runs.
    pub fn start(&'static self, open: impl FnMut() -> Opened + Send + 'static) {
        if !self.configured() {
            self.unavailable(OverlayUnavailableReason::NotEnabledByHost);
            return;
        }
        let (control, wakes) = channel();
        if self.control.set(control).is_err() {
            return;
        }
        let thread = std::thread::Builder::new().name("cua-overlay".into());
        let spawned = thread.spawn(move || {
            let reason = HostThread::new(self, Box::new(open)).run(&wakes);
            self.unavailable(reason);
        });
        if let Err(error) = spawned {
            tracing::error!("cannot start the cursor overlay: {error}");
            self.unavailable(OverlayUnavailableReason::SpawnFailed);
        }
        // Commands may have come before there was a thread to wake.
        self.wake();
        // So may a readiness check. The swaps here and in `ensure_ready` are
        // ordered, so at least one side sees the other; a second `Open` does
        // nothing.
        if self.open_requested.swap(false, Ordering::AcqRel) {
            self.request_open();
        }
    }

    /// Whether this process was started with an overlay.
    pub fn configured(&self) -> bool {
        lock(&self.model).as_ref().is_some_and(|m| m.config.enabled)
    }

    /// Report the overlay as gone. The first reason wins.
    pub fn unavailable(&self, reason: OverlayUnavailableReason) {
        self.state.mark_unavailable(reason);
        self.shown.store(false, Ordering::Release);
        lock(&self.windows).clear();
    }

    fn request_open(&self) {
        if let Some(control) = self.control.get() {
            let _ = control.send(Control::Open);
        }
    }

    /// Whether the overlay can draw, opening its surface if nothing did yet.
    /// The host may still be on its way to [`Self::start`], as on macOS where
    /// the main thread launches AppKit first, so this waits for it.
    pub async fn ensure_ready(&'static self) -> Result<(), OverlayUnavailableReason> {
        if self.state.state() == OverlayHostState::NotStarted && self.configured() {
            self.state.mark_starting();
            self.open_requested.swap(true, Ordering::AcqRel);
            self.request_open();
        }
        self.state
            .wait_ready_async(DEFAULT_OVERLAY_STARTUP_TIMEOUT)
            .await
    }

    /// Change `key`'s cursor. Returns whether an overlay took the command.
    pub fn send(&self, key: &str, command: OverlayCommand) -> bool {
        let stopped = matches!(self.state.state(), OverlayHostState::Unavailable(_));
        // Input queued before its session ended must not bring the cursor back.
        if stopped || !draws_cursor(key) || session::is_session_ended(key) {
            return false;
        }
        {
            let mut model = lock(&self.model);
            let Some(model) = model.as_mut().filter(|model| model.config.enabled) else {
                return false;
            };
            // Bring the clock up to now, so a new glide starts at its start.
            model.step();
            model.cursors.apply(key, command);
        }
        self.wake();
        true
    }

    /// Turn `key`'s cursor on or off once a working overlay is certain.
    pub async fn set_enabled(
        &'static self,
        key: &str,
        enabled: bool,
    ) -> Result<(), OverlayUnavailableReason> {
        controllable(key)?;
        self.ensure_ready().await?;
        self.send(key, OverlayCommand::SetEnabled(enabled))
            .then_some(())
            .ok_or(OverlayUnavailableReason::RendererStopped)
    }

    /// Drop an ended session's cursor, and nobody else's.
    pub fn remove(&self, key: &str) {
        let removed = lock(&self.model)
            .as_mut()
            .is_some_and(|model| model.cursors.remove(key));
        if removed {
            self.wake();
        }
    }

    /// Repaint and restack now, such as after another window was raised.
    pub fn wake(&self) {
        let Some(control) = self.control.get() else {
            return;
        };
        if !self.waking.swap(true, Ordering::AcqRel) {
            let _ = control.send(Control::Wake);
        }
    }

    /// Read the display layout and settings again, however new the last ones
    /// are.
    pub fn displays_changed(&self) {
        self.moved_displays.store(true, Ordering::Release);
        self.wake();
    }

    fn read<T>(&self, key: &str, read: impl FnOnce(&CursorState) -> T) -> Option<T> {
        lock(&self.model).as_ref()?.cursors.get(key).map(read)
    }

    /// Whether `key`'s cursor is on. A session without one yet follows the
    /// process's setting.
    pub fn is_enabled(&self, key: &str) -> bool {
        self.read(key, |cursor| cursor.enabled)
            .unwrap_or_else(|| self.configured())
    }

    /// Whether `key`'s label may show under its cursor.
    pub fn shows_label(&self, key: &str) -> bool {
        self.read(key, |cursor| cursor.show_label).unwrap_or(true)
    }

    /// Where `key`'s hotspot is now, including during a glide.
    pub fn position(&self, key: &str) -> Option<(f64, f64)> {
        self.read(key, CursorState::position).flatten()
    }

    /// Where `key`'s hotspot comes to rest.
    pub fn resting_position(&self, key: &str) -> Option<(f64, f64)> {
        self.read(key, CursorState::target).flatten()
    }

    /// Whether `key`'s cursor is on screen.
    pub fn is_visible(&self, key: &str) -> bool {
        lock(&self.model)
            .as_ref()
            .is_some_and(|m| m.cursors.visible().iter().any(|(k, ..)| *k == key))
    }

    /// Native ids of the overlay's own windows. Captures, window lists and
    /// focus guards leave these out.
    pub fn excluded_window_ids(&self) -> Vec<u64> {
        lock(&self.windows).clone()
    }

    pub fn owns_window(&self, id: u64) -> bool {
        lock(&self.windows).contains(&id)
    }

    /// Whether a screen capture taken now could contain overlay pixels.
    pub fn may_show_pixels(&self) -> bool {
        self.shown.load(Ordering::Acquire)
    }

    /// Frames given to the surface so far.
    pub fn frames(&self) -> u64 {
        self.frames.load(Ordering::Acquire)
    }

    /// Take every cursor off the screen for one capture and paint nothing until
    /// the result is dropped. `Err` says why pixels may still be there.
    pub fn conceal(&'static self, timeout: Duration) -> Result<Concealed, String> {
        let mut concealed = Concealed {
            host: self,
            tiles: Vec::new(),
        };
        let (reply, answer) = channel();
        let sent = self.control.get().map(|c| c.send(Control::Conceal(reply)));
        if !matches!(sent, Some(Ok(()))) {
            return Ok(concealed);
        }
        match answer.recv_timeout(timeout) {
            Ok(Ok(tiles)) => {
                concealed.tiles = tiles;
                Ok(concealed)
            }
            Ok(Err(error)) => Err(error),
            Err(_) => Err(format!(
                "the agent cursor overlay did not hide within {} ms",
                timeout.as_millis()
            )),
        }
    }

    fn on_event(&self, event: CursorEvent) {
        let (session, command) = match event {
            CursorEvent::SetSessionLabel { session, label } => {
                (session, OverlayCommand::SetSessionLabel(label))
            }
            CursorEvent::SetSessionLabelVisible { session, visible } => {
                (session, OverlayCommand::SetSessionLabelVisible(visible))
            }
            CursorEvent::Action { session, doing } => (session, work(doing)),
        };
        self.send(&session, command);
    }
}

/// How a cursor shows that its session began (or, for `None`, ended) an action.
fn work(doing: Option<CursorAction>) -> OverlayCommand {
    match doing {
        None => OverlayCommand::EndWork,
        Some(CursorAction::Text | CursorAction::Key) => {
            OverlayCommand::BeginWork(AgentCursorState::Typing)
        }
        // Sessions, permissions and settings are not work on the desktop:
        // they read state but do not act on it visibly.
        Some(CursorAction::Idle | CursorAction::System) => OverlayCommand::Touch,
        Some(_) => OverlayCommand::BeginWork(AgentCursorState::Active),
    }
}

impl Default for OverlayHost {
    fn default() -> Self {
        Self::new()
    }
}

/// The overlay is off the screen while this lives.
pub struct Concealed {
    host: &'static OverlayHost,
    /// What was on screen before.
    pub tiles: Vec<Tile>,
}

impl Drop for Concealed {
    fn drop(&mut self) {
        if let Some(control) = self.host.control.get() {
            let _ = control.send(Control::Reveal);
        }
    }
}

/// A cursor's last raster, reused while its look stays the same.
struct Cached {
    look: Look,
    raster: Raster,
    pixels: Arc<Vec<u8>>,
    serial: u64,
}

/// What to draw for one session, copied out of the model.
struct Sprite {
    session: SessionKey,
    at: (f64, f64),
    pin: Option<u64>,
    pose: Pose,
    state: AgentCursorState,
    light: Light,
    alpha: f64,
}

struct HostThread {
    host: &'static OverlayHost,
    open: Box<dyn FnMut() -> Opened>,
    surface: Option<Box<dyn OverlaySurface>>,
    displays: Vec<Display>,
    cache: HashMap<SessionKey, Cached>,
    /// The artwork for every display scale in use.
    atlases: Vec<Atlas>,
    serial: u64,
    shown: Vec<Tile>,
    concealed: bool,
    /// A command arrived since the last painted frame.
    commanded: bool,
    restacks: u8,
    painted: Option<Instant>,
    synced: Option<Instant>,
}

impl HostThread {
    fn new(host: &'static OverlayHost, open: Box<dyn FnMut() -> Opened>) -> Self {
        Self {
            host,
            open,
            surface: None,
            displays: Vec::new(),
            cache: HashMap::new(),
            atlases: Vec::new(),
            serial: 0,
            shown: Vec::new(),
            concealed: false,
            commanded: false,
            restacks: 0,
            painted: None,
            synced: None,
        }
    }

    /// Returns why the overlay stopped.
    fn run(mut self, wakes: &Receiver<Control>) -> OverlayUnavailableReason {
        let mut timer = None;
        loop {
            #[cfg(test)]
            self.host
                .parked
                .store(timer.is_none_or(|due| due > FRAME), Ordering::Release);
            let first = match timer {
                None => wakes.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some(timer) => wakes.recv_timeout(timer),
            };
            if matches!(first, Err(RecvTimeoutError::Disconnected)) {
                return OverlayUnavailableReason::RendererStopped;
            }
            #[cfg(test)]
            self.host.parked.store(false, Ordering::Release);
            let taken = first
                .into_iter()
                .chain(wakes.try_iter())
                .try_for_each(|control| self.on_control(control));
            // Cleared after the queue is empty: a wake taken from it with the
            // flag still set would silence every later one. Cleared before
            // the cursors are read, so no change is missed.
            self.host.waking.store(false, Ordering::Release);
            match taken.and_then(|()| self.frame()) {
                Ok(next) => timer = next,
                Err(reason) => return reason,
            }
        }
    }

    fn on_control(&mut self, control: Control) -> Result<(), OverlayUnavailableReason> {
        self.commanded = true;
        match control {
            Control::Wake => {}
            Control::Open => {
                self.surface()?;
            }
            Control::Conceal(reply) => {
                self.concealed = true;
                let shown = self.shown.clone();
                let hidden = self.present(Vec::new());
                let _ = reply.send(match hidden {
                    Ok(()) => Ok(shown),
                    Err(reason) => Err(format!("the overlay stopped: {}", reason.as_str())),
                });
                hidden?;
            }
            Control::Reveal => self.concealed = false,
        }
        Ok(())
    }

    fn surface(&mut self) -> Result<&mut Box<dyn OverlaySurface>, OverlayUnavailableReason> {
        if self.surface.is_none() {
            self.host.state.mark_starting();
            self.surface = Some((self.open)()?);
            self.displays.clear();
            self.host.state.mark_running();
        }
        self.surface
            .as_mut()
            .ok_or(OverlayUnavailableReason::InitializationFailed)
    }

    /// Paint one frame and say when the next is due. `None` parks the host.
    fn frame(&mut self) -> Result<Option<Duration>, OverlayUnavailableReason> {
        let started = Instant::now();
        if self.concealed {
            return Ok(None);
        }
        // Commands can arrive faster than frames, as in a drag.
        if let Some(due) = self
            .painted
            .map(|at| at + FRAME)
            .filter(|due| *due > started)
        {
            return Ok(Some(due - started));
        }
        let (activity, next_change, sprites) = {
            let mut model = lock(&self.host.model);
            let Some(model) = model.as_mut() else {
                return Ok(None);
            };
            (
                model.step(),
                model.cursors.next_change(),
                sprites(&model.cursors),
            )
        };
        if std::mem::take(&mut self.commanded) {
            self.restacks = RESTACKS;
            let moved = self.host.moved_displays.swap(false, Ordering::AcqRel);
            if moved || self.synced.is_none_or(|at| at.elapsed() > RESYNC_AFTER) {
                self.displays.clear();
            }
        }
        let tiles = if sprites.is_empty() {
            Vec::new()
        } else {
            self.tiles(sprites)?
        };
        let showing = !tiles.is_empty();
        self.present(tiles)?;
        self.painted = Some(started);

        if activity == Activity::Animating {
            return Ok(Some(FRAME.saturating_sub(started.elapsed())));
        }
        let change = next_change.map(Duration::from_secs_f64);
        if showing && self.restacks > 0 {
            self.restacks -= 1;
            return Ok(Some(
                change.map_or(RESTACK_AFTER, |at| at.min(RESTACK_AFTER)),
            ));
        }
        Ok(change)
    }

    /// Give the surface a frame, reopening a lost one once.
    fn present(&mut self, tiles: Vec<Tile>) -> Result<(), OverlayUnavailableReason> {
        if tiles.is_empty() && self.shown.is_empty() {
            return Ok(());
        }
        if let Err(SurfaceLost(error)) = self.surface()?.present(&tiles) {
            tracing::warn!("cursor overlay surface lost: {error}");
            self.surface = None;
            self.surface()?
                .present(&tiles)
                .map_err(|SurfaceLost(error)| {
                    tracing::error!("cursor overlay stopped: {error}");
                    OverlayUnavailableReason::RendererStopped
                })?;
        }
        let windows = self.surface()?.excluded_window_ids();
        *lock(&self.host.windows) = windows;
        self.host.shown.store(!tiles.is_empty(), Ordering::Release);
        self.host.frames.fetch_add(1, Ordering::AcqRel);
        self.shown = tiles;
        Ok(())
    }

    fn tiles(&mut self, sprites: Vec<Sprite>) -> Result<Vec<Tile>, OverlayUnavailableReason> {
        if self.displays.is_empty() {
            self.synced = Some(Instant::now());
            self.displays = match self.surface()?.sync_displays() {
                Ok(displays) => displays,
                Err(SurfaceLost(error)) => {
                    tracing::warn!("cursor overlay display query failed: {error}");
                    self.surface = None;
                    self.surface()?
                        .sync_displays()
                        .map_err(|_| OverlayUnavailableReason::NoDisplay)?
                }
            };
            self.atlases.retain(|atlas| {
                self.displays
                    .iter()
                    .any(|d| artwork_scale(d) == atlas.scale())
            });
            let system = self.surface()?.prefers_reduced_motion();
            if let Some(model) = lock(&self.host.model).as_mut() {
                model.cursors.reduced_motion = model.config.reduced_motion.applies(system);
            }
        }
        let mut cache = std::mem::take(&mut self.cache);
        let tiles = sprites
            .into_iter()
            .filter_map(|sprite| {
                let cached = cache.remove(&sprite.session);
                let (tile, cached) = self.tile(sprite, cached)?;
                self.cache.insert(tile.session.clone(), cached);
                Some(tile)
            })
            .collect();
        Ok(tiles)
    }

    fn tile(&mut self, sprite: Sprite, cached: Option<Cached>) -> Option<(Tile, Cached)> {
        // Off every display the nearest one sets the scale, and nothing shows.
        let display = *self
            .displays
            .iter()
            .min_by(|a, b| a.distance(sprite.at).total_cmp(&b.distance(sprite.at)))?;
        let look = Look {
            fill: sprite.pose.fill,
            label: sprite.pose.label.clone(),
            state: sprite.state,
            light: sprite.light,
            alpha: sprite.alpha as f32,
            scale: artwork_scale(&display),
        };
        let cached = match cached.filter(|cached| cached.look == look) {
            Some(cached) => cached,
            None => {
                let mut raster = rasterize(&look, self.atlas(look.scale)?)?;
                self.serial += 1;
                Cached {
                    pixels: Arc::new(std::mem::take(&mut raster.pixels)),
                    look,
                    raster,
                    serial: self.serial,
                }
            }
        };
        let scale = sane_scale(display.pixels_per_unit);
        let place = |at: f64, hotspot: i32| ((at * scale).round() - f64::from(hotspot)) / scale;
        let tile = Tile {
            x: place(sprite.at.0, cached.raster.hotspot.0),
            y: place(sprite.at.1, cached.raster.hotspot.1),
            width: cached.raster.width,
            height: cached.raster.height,
            scale,
            pixels: cached.pixels.clone(),
            serial: cached.serial,
            session: sprite.session,
            pin: sprite.pin,
            pose: sprite.pose,
        };
        let on_screen = self.displays.iter().any(|display| display.shows(&tile));
        on_screen.then_some((tile, cached))
    }

    fn atlas(&mut self, scale: f32) -> Option<&Atlas> {
        let known = self.atlases.iter().position(|a| a.scale() == scale);
        let index = match known {
            Some(index) => index,
            None => {
                self.atlases.push(Atlas::new(scale)?);
                self.atlases.len() - 1
            }
        };
        self.atlases.get(index)
    }
}

fn artwork_scale(display: &Display) -> f32 {
    sane_scale(display.scale) as f32
}

/// Copy what is visible out of the model, so painting never holds its lock.
fn sprites(cursors: &Cursors) -> Vec<Sprite> {
    let visible = cursors.visible();
    let labels = match settings::badges() {
        BadgeMode::Off => false,
        BadgeMode::Verbose => true,
        BadgeMode::Minimal => visible.len() > 1,
    };
    visible
        .into_iter()
        .filter_map(|(session, cursor, alpha)| {
            Some(Sprite {
                at: cursor.position()?,
                pin: cursor.pin,
                pose: Pose {
                    at: cursor.position()?,
                    target: cursor.target()?,
                    fill: session_fill(session),
                    label: cursor.label.clone().filter(|_| labels && cursor.show_label),
                    clicks: cursor.clicks,
                    acted: cursor.acted,
                },
                state: cursor.state(),
                light: cursor.light(cursors.reduced_motion),
                alpha,
                session: session.clone(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ReducedMotion;
    use std::sync::atomic::AtomicUsize;
    use OverlayCommand::*;

    /// Everything a fake surface was asked to do.
    #[derive(Default)]
    struct Screen {
        frames: Mutex<Vec<Vec<Tile>>>,
        opened: AtomicUsize,
        synced: AtomicUsize,
        fail_next: AtomicBool,
        send_on_open: AtomicBool,
        reduced_motion: AtomicBool,
        host: OnceLock<&'static OverlayHost>,
    }

    struct Fake(Arc<Screen>);

    impl OverlaySurface for Fake {
        fn sync_displays(&mut self) -> Result<Vec<Display>, SurfaceLost> {
            self.0.synced.fetch_add(1, Ordering::AcqRel);
            let display = |x, scale| Display {
                x,
                y: 0.0,
                width: 1000.0,
                height: 800.0,
                scale,
                pixels_per_unit: scale,
            };
            Ok(vec![display(0.0, 1.0), display(1000.0, 2.0)])
        }

        fn present(&mut self, tiles: &[Tile]) -> Result<(), SurfaceLost> {
            if self.0.fail_next.swap(false, Ordering::AcqRel) {
                return Err(SurfaceLost("compositor restarted".into()));
            }
            lock(&self.0.frames).push(tiles.to_vec());
            Ok(())
        }

        fn excluded_window_ids(&self) -> Vec<u64> {
            vec![7, 8]
        }

        fn prefers_reduced_motion(&self) -> bool {
            self.0.reduced_motion.load(Ordering::Acquire)
        }
    }

    impl Screen {
        fn frames(&self) -> usize {
            lock(&self.frames).len()
        }

        fn last(&self) -> Vec<Tile> {
            lock(&self.frames).last().cloned().unwrap_or_default()
        }

        /// Wait until the host stopped painting, and return the last frame.
        fn settled(&self) -> Vec<Tile> {
            let host = self.host.get().unwrap();
            // `parked` is cleared before `waking`, so read them in this order.
            while host.waking.load(Ordering::Acquire) || !host.parked.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
            self.last()
        }
    }

    /// A host that takes commands and has no thread yet.
    fn configured(config: CursorConfig) -> &'static OverlayHost {
        let host: &'static OverlayHost = Box::leak(Box::default());
        *lock(&host.model) = Some(Model {
            cursors: Cursors::new(config.reduced_motion.applies(false), config.idle_hide_ms),
            config,
            at: Instant::now(),
        });
        host
    }

    fn running(config: CursorConfig) -> (&'static OverlayHost, Arc<Screen>) {
        let host = configured(config);
        let screen = Arc::new(Screen::default());
        let surface = screen.clone();
        let _ = screen.host.set(host);
        host.start(move || {
            surface.opened.fetch_add(1, Ordering::AcqRel);
            if surface.send_on_open.load(Ordering::Acquire) {
                host.send("during", SetSessionLabel("Shows nothing".into()));
            }
            Ok(Box::new(Fake(surface.clone())))
        });
        (host, screen)
    }

    /// Until the host has made its last restack after a command.
    const RESTED: Duration = RESTACK_AFTER.saturating_mul(RESTACKS as u32 + 2);

    /// Wait for what `settled` cannot see coming.
    fn eventually(done: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        done()
    }

    fn sessions(tiles: &[Tile]) -> Vec<&str> {
        tiles.iter().map(|tile| tile.session.as_str()).collect()
    }

    #[test]
    fn a_resting_overlay_parks_and_paints_nothing() {
        let (host, screen) = running(CursorConfig::default());
        assert!(host.send("idle-park", SnapTo { x: 10.0, y: 10.0 }));
        assert!(host.send("idle-park", MoveTo { x: 300.0, y: 10.0 }));
        screen.settled();
        let glide = screen.frames();
        // Two commands paint two frames; the rest is the glide, on a busy host too.
        assert!(glide >= 4, "{glide} frames for a 140 ms glide");
        std::thread::sleep(RESTED);
        let rested = screen.frames();
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(screen.frames(), rested, "an idle overlay paints no frame");
        assert_eq!(host.frames() as usize, rested);
    }

    #[test]
    fn a_cursor_is_restacked_a_few_times_and_then_parks() {
        for (pin, command) in [(None, Unpin), (Some(42), PinAbove(42))] {
            let (host, screen) = running(CursorConfig::default());
            host.send("restack", SnapTo { x: 10.0, y: 10.0 });
            host.send("restack", command);
            std::thread::sleep(RESTED);
            let frames = screen.frames();
            assert!(frames > usize::from(RESTACKS) && frames <= usize::from(RESTACKS) + 2);
            let serials: Vec<u64> = lock(&screen.frames).iter().map(|f| f[0].serial).collect();
            assert!(
                serials.iter().all(|s| *s == serials[0]),
                "nothing repainted"
            );
            std::thread::sleep(RESTACK_AFTER * 3);
            assert_eq!(screen.frames(), frames);
            assert_eq!(screen.last()[0].pin, pin);
        }
    }

    #[test]
    fn hiding_clears_once_and_parks_and_showing_paints_the_next_glide() {
        let (host, screen) = running(CursorConfig::default());
        host.send("toggle", SnapTo { x: 10.0, y: 10.0 });
        assert_eq!(screen.settled().len(), 1);
        assert!(host.may_show_pixels());
        std::thread::sleep(RESTED);

        let before = screen.frames();
        host.send("toggle", SetEnabled(false));
        assert!(!host.is_enabled("toggle"), "the next read sees the change");
        assert!(screen.settled().is_empty());
        assert_eq!(screen.frames(), before + 1, "one clear frame");
        assert!(!host.may_show_pixels());
        // A hidden cursor still follows its session, without any frame.
        host.send("toggle", MoveTo { x: 50.0, y: 10.0 });
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(screen.frames(), before + 1);

        host.send("toggle", SetEnabled(true));
        host.send("toggle", MoveTo { x: 700.0, y: 10.0 });
        let tiles = screen.settled();
        assert!(screen.frames() >= before + 4, "the glide is painted");
        assert_eq!(tiles[0].pose.target, (700.0, 10.0));
    }

    #[test]
    fn a_moving_cursor_keeps_its_pixels_and_its_tile_stays_small() {
        let (host, screen) = running(CursorConfig::default());
        host.send("tile", SnapTo { x: 100.0, y: 100.0 });
        host.send("tile", MoveTo { x: 900.0, y: 700.0 });
        screen.settled();
        let frames = lock(&screen.frames);
        let glide: Vec<&Tile> = frames.iter().map(|tiles| &tiles[0]).collect();
        assert!(glide.iter().all(|tile| tile.serial == glide[0].serial));
        assert!(glide.iter().all(|tile| tile.width * tile.height < 64 * 64));
        assert!(glide.windows(2).all(|pair| pair[1].x >= pair[0].x));
    }

    #[test]
    fn a_click_lights_the_cursor_and_ends_on_the_pixels_it_began_with() {
        let (host, screen) = running(CursorConfig::default());
        host.send("breath", SnapTo { x: 100.0, y: 100.0 });
        let rest = screen.settled().remove(0);
        std::thread::sleep(RESTED);
        let before = screen.frames();
        host.send("breath", ClickPulse { x: 100.0, y: 100.0 });
        let after = screen.settled().remove(0);
        assert_eq!(after.pixels, rest.pixels);
        let frames = lock(&screen.frames);
        let lit = frames[before..].iter().map(|tiles| &tiles[0]);
        assert!(lit.clone().any(|tile| tile.pixels != rest.pixels));
        // Its light stays in the tile, so the hotspot never moves.
        assert!(lit
            .clone()
            .all(|tile| (tile.x, tile.width) == (rest.x, rest.width)));
    }

    #[test]
    fn a_frame_of_a_click_reuses_the_artwork_of_the_last_one() {
        let host = configured(CursorConfig::default());
        let mut thread = HostThread::new(host, Box::new(Blank::open));
        thread.displays = vec![Display {
            x: 0.0,
            y: 0.0,
            width: 1000.0,
            height: 800.0,
            scale: 2.0,
            pixels_per_unit: 2.0,
        }];
        let mut cursors = Cursors::new(false, 0.0);
        cursors.apply("reuse", ClickPulse { x: 10.0, y: 10.0 });
        let mut serials = Vec::new();
        let mut drawn = Vec::new();
        while cursors.step(FRAME.as_secs_f64()) == Activity::Animating {
            let tiles = thread.tiles(sprites(&cursors)).unwrap();
            serials.push(tiles[0].serial);
            drawn.push(thread.atlases[0].drawn());
        }
        assert_eq!(serials.len(), 15, "260 ms at 60 frames a second");
        assert!(serials.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(thread.atlases.len(), 1);
        // The idle and active arrows, the glow and the flash, all in the first.
        assert!(drawn.iter().all(|count| *count == 4), "{drawn:?}");
    }

    #[test]
    fn reduced_motion_follows_the_system_unless_it_is_set() {
        for (setting, system, reduced) in [
            (ReducedMotion::Auto, false, false),
            (ReducedMotion::Auto, true, true),
            (ReducedMotion::On, false, true),
            (ReducedMotion::Off, true, false),
        ] {
            let (host, screen) = running(CursorConfig {
                reduced_motion: setting,
                ..CursorConfig::default()
            });
            screen.reduced_motion.store(system, Ordering::Release);
            host.send("motion", SnapTo { x: 100.0, y: 100.0 });
            screen.settled();
            let now = || lock(&host.model).as_ref().unwrap().cursors.reduced_motion;
            assert_eq!(now(), reduced, "{setting:?}, system {system}");
            // The system's setting changes under a resting cursor.
            screen.reduced_motion.store(!system, Ordering::Release);
            host.displays_changed();
            screen.settled();
            assert_eq!(now(), setting.applies(!system));
        }
    }

    #[test]
    fn a_cursor_shows_what_its_session_does() {
        let host = configured(CursorConfig::default());
        let state = || host.read("doing", CursorState::state).unwrap();
        let act = |doing| {
            let session = "doing".into();
            host.on_event(CursorEvent::Action { session, doing });
        };
        act(Some(CursorAction::System));
        assert_eq!(state(), AgentCursorState::Idle);
        for (action, shown) in [
            (CursorAction::Click, AgentCursorState::Active),
            (CursorAction::Observe, AgentCursorState::Active),
            (CursorAction::Text, AgentCursorState::Typing),
            (CursorAction::Key, AgentCursorState::Typing),
        ] {
            act(Some(action));
            assert_eq!(state(), shown, "{action:?}");
        }
        host.send("doing", SetState(Some(AgentCursorState::Approval)));
        act(None);
        assert_eq!(state(), AgentCursorState::Approval);
    }

    #[test]
    fn reduced_motion_pin_renders_the_cursor_on_the_first_frame() {
        use crate::state::still_breath;
        let mut cursors = Cursors::new(true, 0.0);
        cursors.apply("pin", PinAbove(42));
        cursors.apply("pin", MoveTo { x: 100.0, y: 100.0 });
        cursors.apply("pin", ClickPulse { x: 100.0, y: 100.0 });
        let visible = sprites(&cursors);
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].pin, Some(42));
        assert_eq!(cursors.step(FRAME.as_secs_f64()), Activity::Animating);
        let after = sprites(&cursors);
        assert_eq!(after[0].pin, Some(42));
        let ms = FRAME.as_secs_f64() * 1000.0;
        assert_eq!(after[0].light, still_breath(ms));
        assert!(after[0].light.still > 0.0);
    }

    #[test]
    fn a_tile_uses_the_scale_of_the_display_under_the_hotspot() {
        let (host, screen) = running(CursorConfig::default());
        host.send("scale", SnapTo { x: 999.0, y: 100.0 });
        let low = screen.settled().remove(0);
        host.send(
            "scale",
            SnapTo {
                x: 1000.0,
                y: 100.0,
            },
        );
        let high = screen.settled().remove(0);
        assert_eq!((low.scale, high.scale), (1.0, 2.0));
        assert_eq!(high.width, low.width * 2);
        // Both put the hotspot on the requested point.
        assert_eq!(low.x + f64::from(low.width) / 2.0, 999.0);
        assert_eq!(high.x + f64::from(high.width) / 4.0, 1000.0);
        host.send(
            "scale",
            SnapTo {
                x: 5000.0,
                y: 5000.0,
            },
        );
        assert!(screen.settled().is_empty(), "off every display");
    }

    #[test]
    fn a_changed_layout_is_read_at_once() {
        let (host, screen) = running(CursorConfig::default());
        host.send("layout", SnapTo { x: 10.0, y: 10.0 });
        screen.settled();
        let synced = screen.synced.load(Ordering::Acquire);
        host.displays_changed();
        screen.settled();
        assert_eq!(screen.synced.load(Ordering::Acquire), synced + 1);
    }

    #[test]
    fn sessions_come_and_go_without_touching_each_other() {
        let (host, screen) = running(CursorConfig::default());
        for (key, x) in [("multi-a", 10.0), ("multi-b", 200.0), ("multi-c", 400.0)] {
            host.send(key, SnapTo { x, y: 50.0 });
            host.send(key, SetSessionLabel(key.into()));
        }
        let tiles = screen.settled();
        assert_eq!(sessions(&tiles), ["multi-a", "multi-b", "multi-c"]);
        let fills: Vec<_> = tiles.iter().map(|tile| tile.pose.fill).collect();
        assert!(fills[0] != fills[1] && fills[1] != fills[2]);
        // Several agent cursors carry their names; a single one does not.
        assert_eq!(tiles[1].pose.label.as_deref(), Some("multi-b"));

        host.send("multi-a", SetEnabled(false));
        host.remove("multi-b");
        let tiles = screen.settled();
        assert_eq!(sessions(&tiles), ["multi-c"]);
        assert_eq!(tiles[0].pose.label, None);
        assert_eq!(host.position("multi-b"), None);
        assert_eq!(host.position("multi-a"), Some((10.0, 50.0)));
    }

    #[test]
    fn an_ended_or_human_session_draws_nothing() {
        use cua_driver_core::agent_cursor::{forget_input_origin, set_input_origin, InputOrigin};
        let (host, screen) = running(CursorConfig::default());
        host.send("late-ended", SnapTo { x: 1.0, y: 1.0 });
        screen.settled();
        session::fire_session_end("late-ended");
        host.remove("late-ended");
        assert!(!host.send("late-ended", SnapTo { x: 2.0, y: 2.0 }));
        assert!(screen.settled().is_empty());

        set_input_origin("late-human", InputOrigin::Human);
        assert!(!host.send("late-human", SnapTo { x: 2.0, y: 2.0 }));
        assert_eq!(
            controllable("late-human"),
            Err(OverlayUnavailableReason::SuppressedForSession)
        );
        forget_input_origin("late-human");
        assert!(!host.send("", SnapTo { x: 2.0, y: 2.0 }));
    }

    #[test]
    fn a_capture_conceals_every_cursor_until_it_is_done() {
        let (host, screen) = running(CursorConfig::default());
        host.send("conceal", SnapTo { x: 10.0, y: 10.0 });
        screen.settled();
        assert_eq!(host.excluded_window_ids(), [7, 8]);
        assert!(host.owns_window(8) && !host.owns_window(9));
        let concealed = host.conceal(Duration::from_secs(2)).unwrap();
        assert_eq!(sessions(&concealed.tiles), ["conceal"]);
        assert!(screen.last().is_empty() && !host.may_show_pixels());
        let frames = screen.frames();
        host.send("conceal", MoveTo { x: 90.0, y: 10.0 });
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(screen.frames(), frames, "no frame during the capture");
        drop(concealed);
        assert!(eventually(|| sessions(&screen.last()) == ["conceal"]));
    }

    #[test]
    fn a_lost_surface_is_reopened_with_the_same_cursors() {
        let (host, screen) = running(CursorConfig::default());
        host.send("reopen", SnapTo { x: 10.0, y: 10.0 });
        screen.settled();
        screen.fail_next.store(true, Ordering::Release);
        host.send("reopen", SnapTo { x: 20.0, y: 10.0 });
        assert_eq!(sessions(&screen.settled()), ["reopen"]);
        assert_eq!(screen.opened.load(Ordering::Acquire), 2);
    }

    #[tokio::test]
    async fn a_command_during_a_wake_does_not_silence_the_next_one() {
        let (host, screen) = running(CursorConfig::default());
        screen.settled();
        // A frame that is still due would wake the host anyway.
        std::thread::sleep(FRAME * 3);
        // The surface opens while the host thread handles its wakes.
        screen.send_on_open.store(true, Ordering::Release);
        assert_eq!(host.ensure_ready().await, Ok(()));
        // So would the restacks of a cursor on screen: there is none yet.
        assert!(eventually(|| host.parked.load(Ordering::Acquire)));
        host.send("next", SnapTo { x: 90.0, y: 10.0 });
        assert!(
            eventually(|| sessions(&screen.last()) == ["next"]),
            "a lost wake"
        );
    }

    #[tokio::test]
    async fn an_overlay_that_is_off_or_has_no_display_refuses_without_blocking() {
        let off: &'static OverlayHost = Box::leak(Box::default());
        off.init(CursorConfig {
            enabled: false,
            ..CursorConfig::default()
        });
        off.start(|| unreachable!("a disabled overlay opens no surface"));
        let not_enabled = Err(OverlayUnavailableReason::NotEnabledByHost);
        assert_eq!(off.ensure_ready().await, not_enabled);
        assert!(!off.send("off", SnapTo { x: 1.0, y: 1.0 }));
        assert!(!off.is_enabled("off"));
        assert!(off.conceal(Duration::ZERO).unwrap().tiles.is_empty());

        let absent: &'static OverlayHost = Box::leak(Box::default());
        assert_eq!(absent.ensure_ready().await, not_enabled, "never set up");
        let headless: &'static OverlayHost = Box::leak(Box::default());
        headless.init(CursorConfig::default());
        headless.start(|| Err(OverlayUnavailableReason::NoDisplay));
        assert_eq!(
            headless.set_enabled("headless", true).await,
            Err(OverlayUnavailableReason::NoDisplay)
        );
        assert!(!headless.send("headless", SnapTo { x: 1.0, y: 1.0 }));
        clear_sink();
    }

    fn clear_sink() {
        cua_driver_core::cursor_events::clear_cursor_event_sink();
    }

    #[tokio::test]
    async fn the_surface_opens_for_the_first_cursor_or_a_readiness_check_only() {
        let (host, screen) = running(CursorConfig::default());
        host.send("lazy", SetSessionLabel("Lazy".into()));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(screen.opened.load(Ordering::Acquire), 0);
        assert_eq!(host.ensure_ready().await, Ok(()));
        assert_eq!(screen.opened.load(Ordering::Acquire), 1);
        assert_eq!(host.set_enabled("lazy", false).await, Ok(()));
        assert!(!host.is_enabled("lazy"));
    }

    #[tokio::test]
    async fn a_readiness_check_before_the_start_opens_the_surface_once_started() {
        let host = configured(CursorConfig::default());
        let opened = Arc::new(AtomicU64::new(0));
        let mut ready = std::pin::pin!(host.ensure_ready());
        // Polled once, the check has asked and waits for a thread to answer.
        tokio::select! {
            biased;
            early = &mut ready => panic!("answered before the start: {early:?}"),
            () = std::future::ready(()) => {}
        }
        assert!(host.control.get().is_none());
        let opens = opened.clone();
        host.start(move || {
            opens.fetch_add(1, Ordering::AcqRel);
            Blank::open()
        });
        assert_eq!(ready.await, Ok(()));
        assert_eq!(opened.load(Ordering::Acquire), 1);
    }
}

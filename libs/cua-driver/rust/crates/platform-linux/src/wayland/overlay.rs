// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Native-Wayland agent-cursor overlay via `zwlr_layer_shell_v1`.
//!
//! The shared Linux render loop feeds a click-through layer surface on each
//! enabled output. The owner connects only for a positioned cursor, keeps
//! native buffer and frame callbacks here and checks for topology changes
//! once per second while parked.

use std::collections::{HashMap, HashSet};
use std::sync::{mpsc::Receiver, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::connection::{client_state, ignore_events, Client, Global, Globals};
use crate::overlay::{self, Command, RenderMap, OVERLAY};
use cua_driver_core::agent_cursor::OverlayUnavailableReason;
use cursor_overlay::{
    CursorKey, CursorMap, KeyedOverlayCommand, OverlayCommand, OverlayMsg, RenderStateCore,
    ScreenFrame,
};
use wayland_client::{
    globals::{registry_queue_init, GlobalListContents},
    protocol::{
        wl_buffer::WlBuffer,
        wl_callback::{self, WlCallback},
        wl_compositor::WlCompositor,
        wl_output::WlOutput,
        wl_region::WlRegion,
        wl_registry,
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
    },
    Connection, Dispatch, Proxy, QueueHandle,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

static LAYER_SHELL_PROBE: OnceLock<Result<(), OverlayUnavailableReason>> = OnceLock::new();
struct LayerShellProbe;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for LayerShellProbe {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// Probe the compositor's advertised Wayland globals once without binding or
/// creating any surface. Distinguishes an unreachable display or zero
/// `wl_output`s (`NoDisplay`) from a compositor missing `wl_compositor`,
/// `wl_shm`, or `zwlr_layer_shell_v1` (`UnsupportedCompositor`).
pub(crate) fn probe() -> Result<(), OverlayUnavailableReason> {
    *LAYER_SHELL_PROBE.get_or_init(|| {
        let Ok(conn) = Connection::connect_to_env() else {
            return Err(OverlayUnavailableReason::NoDisplay);
        };
        let Ok((globals, _queue)) = registry_queue_init::<LayerShellProbe>(&conn) else {
            return Err(OverlayUnavailableReason::InitializationFailed);
        };
        globals.contents().with_list(|list| {
            overlay::classify_layer_shell_globals(
                list.iter().map(|global| global.interface.as_str()),
            )
        })
    })
}

/// Probe once so a queued command is never mistaken for a usable layer-shell
/// backend. This lets an older compositor helper remain a real fallback when
/// the compositor does not advertise `zwlr_layer_shell_v1`, `wl_compositor`,
/// `wl_shm`, or an active `wl_output`.
pub fn available() -> bool {
    probe().is_ok()
}

/// Complete only after the owning cursor's arrival buffer receives a compositor
/// frame callback. Queue loss, renderer failure and timeout refuse input.
pub async fn animate_and_wait(key: CursorKey, x: f64, y: f64) -> anyhow::Result<()> {
    // A human-origin session draws no cursor (its client draws the person's
    // own), so there is no glide to wait for and nothing to enable or move.
    if !overlay::draws_cursor(&key)
        || !overlay::configured()
        || overlay::wayland_overlay_backend() != overlay::WaylandOverlayBackend::LayerShell
    {
        return Ok(());
    }
    anyhow::ensure!(available(), "Wayland arrival renderer unavailable");
    let (done, arrived) = tokio::sync::oneshot::channel();
    let arrival = Arc::new(ArrivalFrame::new(key, done));
    // Cancellation also destroys a pending callback while the owner thread is
    // stalled in a compositor roundtrip. A late event cannot authorize input.
    let _cancel_on_drop = CancelArrivalOnDrop(Arc::downgrade(&arrival));
    overlay::renderer()
        .map_err(|why| anyhow::anyhow!("Wayland overlay unavailable: {why:?}"))?
        .try_send(Command::Arrival(Arrival {
            x,
            y,
            frame: arrival,
        }))
        .map_err(|_| anyhow::anyhow!("Wayland overlay rejected arrival request"))?;
    wait_for_arrival(arrived, Duration::from_secs(10)).await
}

async fn wait_for_arrival(
    arrived: tokio::sync::oneshot::Receiver<()>,
    budget: Duration,
) -> anyhow::Result<()> {
    tokio::time::timeout(budget, arrived)
        .await
        .map_err(|_| anyhow::anyhow!("Wayland cursor arrival timed out; click not sent"))?
        .map_err(|_| anyhow::anyhow!("Wayland cursor arrival cancelled; click not sent"))
}

pub(crate) struct Arrival {
    x: f64,
    y: f64,
    frame: Arc<ArrivalFrame>,
}

struct ArrivalFrame {
    key: CursorKey,
    state: std::sync::Mutex<ArrivalFrameState>,
}

struct ArrivalFrameState {
    done: Option<tokio::sync::oneshot::Sender<()>>,
    callback: Option<WlCallback>,
}

impl ArrivalFrame {
    fn new(key: CursorKey, done: tokio::sync::oneshot::Sender<()>) -> Self {
        Self {
            key,
            state: std::sync::Mutex::new(ArrivalFrameState {
                done: Some(done),
                callback: None,
            }),
        }
    }

    fn is_pending(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .done
            .as_ref()
            .is_some_and(|done| !done.is_closed())
    }

    fn arm(&self, callback: WlCallback) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.done.as_ref().is_some_and(|done| !done.is_closed()) {
            state.callback = Some(callback);
            true
        } else {
            drop(state);
            destroy_cancelled_callback(callback);
            false
        }
    }

    fn complete(&self) {
        let mut state = self.state.lock().unwrap();
        // wl_callback.done is a destructor event: wayland-client releases the
        // protocol object automatically. Clear our handle before waking input.
        state.callback.take();
        if let Some(done) = state.done.take() {
            let _ = done.send(());
        }
    }

    fn cancel(&self) {
        let mut state = self.state.lock().unwrap();
        state.done.take(); // Dropping the sender explicitly cancels its receiver.
        let callback = state.callback.take();
        drop(state);
        if let Some(callback) = callback {
            destroy_cancelled_callback(callback);
        }
    }
}

fn destroy_cancelled_callback(callback: WlCallback) {
    // wl_callback has no destructor request. This is the supported equivalent
    // of wl_proxy_destroy; later done events for this object are ignored.
    if let Some(backend) = callback.backend().upgrade() {
        let _ = backend.destroy_object(&callback.id());
    }
}

struct CancelArrivalOnDrop(std::sync::Weak<ArrivalFrame>);

impl Drop for CancelArrivalOnDrop {
    fn drop(&mut self) {
        if let Some(arrival) = self.0.upgrade() {
            arrival.cancel();
        }
    }
}

#[derive(Default)]
pub(crate) struct ArrivalRequests {
    moving: HashMap<CursorKey, Arrival>,
    frames: HashMap<CursorKey, Arc<ArrivalFrame>>,
}

impl ArrivalRequests {
    pub(crate) fn begin(&mut self, render: &mut RenderMap, request: Arrival) -> Option<OverlayMsg> {
        let key = request.frame.key.clone();
        if render.ended.contains(&key) || !request.frame.is_pending() {
            request.frame.cancel();
            return None;
        }
        let (x, y) = (request.x, request.y);
        render.apply_command(key.clone(), OverlayCommand::SetEnabled(true));
        let heading = std::f64::consts::FRAC_PI_4;
        let reduced_motion = render
            .cursors
            .get(&key)
            .is_some_and(|core| core.visual.reduced_motion == cursor_overlay::ReducedMotion::On);
        let command = if reduced_motion {
            let (x, y) = cursor_overlay::anchor_for_pointer(x, y, heading);
            OverlayCommand::SnapTo {
                x,
                y,
                heading_radians: Some(heading),
            }
        } else {
            OverlayCommand::MoveTo {
                x,
                y,
                end_heading_radians: heading,
                target: None,
            }
        };
        self.replace(key.clone(), request);
        Some(OverlayMsg::Cmd(KeyedOverlayCommand { key, cmd: command }))
    }

    pub(crate) fn cancel(&mut self, key: &CursorKey) {
        if let Some(arrival) = self.moving.remove(key) {
            arrival.frame.cancel();
        }
        if let Some(frame) = self.frames.remove(key) {
            frame.cancel();
        }
    }

    fn replace(&mut self, key: CursorKey, arrival: Arrival) {
        self.cancel(&key);
        if arrival.frame.is_pending() {
            self.moving.insert(key, arrival);
        }
    }

    fn prune_cancelled(&mut self) {
        self.moving.retain(|_, arrival| {
            let pending = arrival.frame.is_pending();
            if !pending {
                arrival.frame.cancel();
            }
            pending
        });
        self.frames.retain(|_, frame| {
            let pending = frame.is_pending();
            if !pending {
                frame.cancel();
            }
            pending
        });
    }

    fn pending(&self) -> bool {
        !self.moving.is_empty() || !self.frames.is_empty()
    }

    fn complete(&mut self, frame: &Arc<ArrivalFrame>) {
        // Arc identity is this request's generation. A late callback for an old
        // request must neither remove nor complete a newer request for this key.
        if self
            .frames
            .get(&frame.key)
            .is_some_and(|current| Arc::ptr_eq(current, frame))
        {
            self.frames.remove(&frame.key);
            frame.complete();
        }
    }
}

impl Drop for ArrivalRequests {
    fn drop(&mut self) {
        for arrival in self.moving.values() {
            arrival.frame.cancel();
        }
        for frame in self.frames.values() {
            frame.cancel();
        }
    }
}

impl Dispatch<WlCallback, Arc<ArrivalFrame>> for OverlayState {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        data: &Arc<ArrivalFrame>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            state.arrivals.complete(data);
        }
    }
}

fn arrived_at(core: &RenderStateCore, x: f64, y: f64) -> bool {
    let target = cursor_overlay::anchor_for_pointer(x, y, std::f64::consts::FRAC_PI_4);
    core.visible
        && !core.is_moving()
        && (core.pos.0 - target.0).abs() < 1e-6
        && (core.pos.1 - target.1).abs() < 1e-6
}

// ── owner thread ─────────────────────────────────────────────────────────

struct OverlayState {
    compositor: Option<WlCompositor>,
    shm: Option<WlShm>,
    layer_shell: Option<ZwlrLayerShellV1>,
    xdg_output_manager: Option<ZxdgOutputManagerV1>,
    outputs: HashMap<u32, NativeOutput>,
    /// Outputs whose most recently committed buffer contains cursor pixels.
    /// Usually this contains exactly one output; keeping a set makes hide,
    /// removal, and topology changes clear every previously painted surface.
    painted_outputs: HashSet<u32>,
    /// Configured layer surfaces that have received at least one wl_buffer.
    /// This is intentionally separate from `painted_outputs`: every new or
    /// reconfigured surface needs a one-shot transparent commit to complete
    /// its layer-shell handshake, but stable empty surfaces must not trigger
    /// recurring full-output SHM redraws.
    initialized_outputs: HashSet<u32>,
    topology_dirty: bool,
    /// The compositor may read each buffer up to wl_buffer.release.
    pending_buffers: HashMap<u32, super::shm::Buffer>,
    arrivals: ArrivalRequests,
}

struct NativeOutput {
    output: WlOutput,
    xdg_output: Option<ZxdgOutputV1>,
    surface: Option<WlSurface>,
    layer_surface: Option<ZwlrLayerSurfaceV1>,
    wl_origin: Option<(i32, i32)>,
    logical_origin: Option<(i32, i32)>,
    logical_size: Option<(u32, u32)>,
    configured_size: Option<(u32, u32)>,
    mode_size: Option<(u32, u32)>,
    scale: i32,
    name: Option<String>,
    closed: bool,
}

impl NativeOutput {
    fn new(output: WlOutput) -> Self {
        Self {
            output,
            xdg_output: None,
            surface: None,
            layer_surface: None,
            wl_origin: None,
            logical_origin: None,
            logical_size: None,
            configured_size: None,
            mode_size: None,
            scale: 1,
            name: None,
            closed: false,
        }
    }

    fn layout(&self, id: u32) -> Option<OutputLayout> {
        if self.layer_surface.is_none() || self.configured_size.is_none() {
            return None;
        }
        let (origin_x, origin_y) = self.logical_origin.or(self.wl_origin).unwrap_or((0, 0));
        let (width, height) = self.logical_size.or(self.configured_size).or_else(|| {
            let scale = self.scale.max(1) as u32;
            self.mode_size
                .map(|(width, height)| ((width / scale).max(1), (height / scale).max(1)))
        })?;
        (width > 0 && height > 0).then_some(OutputLayout {
            id,
            origin_x,
            origin_y,
            width,
            height,
        })
    }

    fn destroy_surfaces(&mut self) {
        self.close_layer();
        if let Some(xdg_output) = self.xdg_output.take() {
            xdg_output.destroy();
        }
    }

    fn close_layer(&mut self) {
        if let Some(layer_surface) = self.layer_surface.take() {
            layer_surface.destroy();
        }
        if let Some(surface) = self.surface.take() {
            surface.destroy();
        }
        self.configured_size = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OutputLayout {
    id: u32,
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
}

impl OutputLayout {
    fn frame(&self) -> ScreenFrame {
        ScreenFrame::new(
            f64::from(self.origin_x),
            f64::from(self.origin_y),
            f64::from(self.width),
            f64::from(self.height),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct SelectedOutput {
    id: u32,
    local_x: f64,
    local_y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameTarget {
    id: u32,
}

#[derive(Clone, Copy)]
struct OutputData {
    id: u32,
}

#[derive(Clone, Copy)]
struct LayerData {
    id: u32,
}

impl OverlayState {
    fn new() -> Self {
        Self {
            compositor: None,
            shm: None,
            layer_shell: None,
            xdg_output_manager: None,
            outputs: HashMap::new(),
            painted_outputs: HashSet::new(),
            initialized_outputs: HashSet::new(),
            topology_dirty: false,
            pending_buffers: HashMap::new(),
            arrivals: ArrivalRequests::default(),
        }
    }
}

fn output_frame(state: &OverlayState) -> Option<ScreenFrame> {
    ScreenFrame::union(
        state
            .outputs
            .iter()
            .filter_map(|(&id, output)| output.layout(id).map(|layout| layout.frame())),
    )
}

fn dbg(msg: &str) {
    if std::env::var_os("CUA_OVERLAY_DEBUG").is_some() {
        eprintln!("[cua-overlay-wl] {msg}");
    }
}

fn select_output(layouts: &[OutputLayout], x: f64, y: f64) -> Option<SelectedOutput> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    layouts
        .iter()
        .filter(|layout| output_contains(layout, x, y))
        .min_by_key(|layout| layout.id)
        .map(|layout| SelectedOutput {
            id: layout.id,
            local_x: x - f64::from(layout.origin_x),
            local_y: y - f64::from(layout.origin_y),
        })
}

fn output_contains(layout: &OutputLayout, x: f64, y: f64) -> bool {
    x.is_finite()
        && y.is_finite()
        && x >= f64::from(layout.origin_x)
        && y >= f64::from(layout.origin_y)
        && x < f64::from(layout.origin_x) + f64::from(layout.width)
        && y < f64::from(layout.origin_y) + f64::from(layout.height)
}

fn frame_plan(
    layouts: &[OutputLayout],
    painted_outputs: &HashSet<u32>,
    initialized_outputs: &HashSet<u32>,
    cursor_positions: impl IntoIterator<Item = (f64, f64)>,
) -> (HashSet<u32>, Vec<FrameTarget>) {
    let selected: HashSet<u32> = cursor_positions
        .into_iter()
        .filter_map(|(x, y)| select_output(layouts, x, y).map(|output| output.id))
        .collect();
    let mut ids: Vec<u32> = painted_outputs.iter().copied().collect();
    ids.extend(
        layouts
            .iter()
            .map(|layout| layout.id)
            .filter(|id| !initialized_outputs.contains(id)),
    );
    for id in &selected {
        if !ids.contains(id) {
            ids.push(*id);
        }
    }
    ids.sort_unstable();
    ids.dedup();
    let targets = ids.into_iter().map(|id| FrameTarget { id }).collect();
    (selected, targets)
}

/// Whether a global logical `[x, y, w, h]` effect rect overlaps an output.
fn effect_rect_intersects_output(layout: &OutputLayout, [x, y, w, h]: [f64; 4]) -> bool {
    let left = f64::from(layout.origin_x);
    let top = f64::from(layout.origin_y);
    w > 0.0
        && h > 0.0
        && x < left + f64::from(layout.width)
        && x + w > left
        && y < top + f64::from(layout.height)
        && y + h > top
}

/// Outputs touched by any effect rect, beyond the one each cursor sits on.
fn effect_spill_outputs(
    layouts: &[OutputLayout],
    effect_rects: impl IntoIterator<Item = [f64; 4]>,
) -> HashSet<u32> {
    let rects: Vec<[f64; 4]> = effect_rects.into_iter().collect();
    layouts
        .iter()
        .filter(|layout| {
            rects
                .iter()
                .any(|rect| effect_rect_intersects_output(layout, *rect))
        })
        .map(|layout| layout.id)
        .collect()
}

fn visible_cores_for_output<'a>(
    cores: &'a CursorMap<RenderStateCore>,
    layouts: &[OutputLayout],
    output_id: u32,
) -> Vec<(&'a CursorKey, &'a RenderStateCore)> {
    let output = layouts.iter().find(|layout| layout.id == output_id);
    let mut visible_cores: Vec<_> = cores
        .iter()
        .filter(|(_, core)| {
            core.is_revealed()
                && (select_output(layouts, core.pos.0, core.pos.1)
                    .is_some_and(|selected| selected.id == output_id)
                    // A cursor on another output whose trail or glow reaches
                    // this one is painted here too, at this output's origin.
                    || output.is_some_and(|layout| {
                        core.effect_bounds()
                            .is_some_and(|rect| effect_rect_intersects_output(layout, rect))
                    }))
        })
        .collect();
    visible_cores.sort_by_key(|(left, _)| *left);
    visible_cores
}

fn ensure_output_resources(state: &mut OverlayState, qh: &QueueHandle<OverlayState>) {
    let ids: Vec<u32> = state.outputs.keys().copied().collect();
    for id in ids {
        ensure_xdg_output(state, id, qh);
        ensure_layer_surface(state, id, qh);
    }
}

fn ensure_xdg_output(state: &mut OverlayState, id: u32, qh: &QueueHandle<OverlayState>) {
    let Some(manager) = state.xdg_output_manager.clone() else {
        return;
    };
    let Some(output) = state.outputs.get_mut(&id) else {
        return;
    };
    if output.xdg_output.is_none() {
        output.xdg_output = Some(manager.get_xdg_output(&output.output, qh, OutputData { id }));
    }
}

fn ensure_layer_surface(state: &mut OverlayState, id: u32, qh: &QueueHandle<OverlayState>) {
    let (Some(compositor), Some(layer_shell)) =
        (state.compositor.clone(), state.layer_shell.clone())
    else {
        return;
    };
    let Some(output) = state.outputs.get_mut(&id) else {
        return;
    };
    if output.layer_surface.is_some() || output.closed {
        return;
    }

    let surface = compositor.create_surface(qh, ());
    let layer_surface = layer_shell.get_layer_surface(
        &surface,
        Some(&output.output),
        Layer::Overlay,
        "cua-agent-cursor".to_string(),
        qh,
        LayerData { id },
    );
    layer_surface.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
    layer_surface.set_size(0, 0);
    layer_surface.set_exclusive_zone(-1);
    layer_surface.set_keyboard_interactivity(KeyboardInteractivity::None);

    let region: WlRegion = compositor.create_region(qh, ());
    surface.set_input_region(Some(&region));
    region.destroy();

    surface.commit();
    output.surface = Some(surface);
    output.layer_surface = Some(layer_surface);
}

/// Retain lifecycle and visual metadata without touching the compositor.
/// Session labels and BeginAction/EndAction also arrive for observation and
/// refused actions; none has a position to paint. Return the first positioned
/// command unapplied so the active loop can drain it and later transitions
/// together, in their original order.
fn wait_for_renderer_command(
    rx: &Receiver<Command>,
    render: &Mutex<Option<RenderMap>>,
) -> Option<Command> {
    while let Ok(command) = rx.recv() {
        let mut guard = render.lock().unwrap();
        let map = guard.as_mut()?;
        match command {
            Command::ShellEnabled { .. } => continue,
            Command::Arrival(ref arrival) => {
                if arrival.frame.is_pending() && !map.ended.contains(&arrival.frame.key) {
                    return Some(command);
                }
                arrival.frame.cancel();
            }
            Command::Message(OverlayMsg::Cmd(ref c))
                if !map.ended.contains(&c.key) && overlay::position(&c.cmd).is_some() =>
            {
                return Some(command);
            }
            Command::Message(msg) => {
                map.apply_msg(msg);
            }
        }
    }
    None
}

pub(crate) fn owner_thread(
    rx: Receiver<Command>,
    render: &Mutex<Option<RenderMap>>,
) -> anyhow::Result<()> {
    let Some(first_command) = wait_for_renderer_command(&rx, render) else {
        return Ok(());
    };
    OVERLAY.state.mark_starting();

    dbg("connecting after positioned cursor command");
    let conn = Connection::connect_to_env().inspect_err(|_| {
        OVERLAY
            .state
            .mark_unavailable(OverlayUnavailableReason::NoDisplay);
    })?;
    render_on(conn, first_command, &rx, render)
}

/// Draw every cursor of `render` on `conn` until the command queue closes.
fn render_on(
    conn: Connection,
    first_command: Command,
    rx: &Receiver<Command>,
    render: &Mutex<Option<RenderMap>>,
) -> anyhow::Result<()> {
    let Client {
        mut queue,
        mut state,
        ..
    } = Client::open(conn, OverlayState::new(), None)?;
    let qh = queue.handle();

    state.compositor.clone().ok_or_else(|| {
        OVERLAY
            .state
            .mark_unavailable(OverlayUnavailableReason::UnsupportedCompositor);
        anyhow::anyhow!("compositor does not expose wl_compositor")
    })?;
    let shm = state.shm.clone().ok_or_else(|| {
        OVERLAY
            .state
            .mark_unavailable(OverlayUnavailableReason::UnsupportedCompositor);
        anyhow::anyhow!("compositor does not expose wl_shm")
    })?;
    state.layer_shell.clone().ok_or_else(|| {
        OVERLAY
            .state
            .mark_unavailable(OverlayUnavailableReason::UnsupportedCompositor);
        anyhow::anyhow!("compositor does not expose zwlr_layer_shell_v1")
    })?;
    if state.outputs.is_empty() {
        OVERLAY
            .state
            .mark_unavailable(OverlayUnavailableReason::NoDisplay);
        anyhow::bail!("compositor exposed no wl_output");
    }

    // Build one fullscreen, click-through layer surface per advertised output.
    ensure_output_resources(&mut state, &qh);

    // Give every enabled output a chance to configure. Disabled outputs may
    // stay advertised without configuring and are excluded from selection.
    for _ in 0..10 {
        queue.roundtrip(&mut state)?;
        ensure_output_resources(&mut state, &qh);
        if state
            .outputs
            .values()
            .filter(|output| output.layer_surface.is_some())
            .all(|output| output.configured_size.is_some())
        {
            break;
        }
    }

    let configured_outputs = state
        .outputs
        .values()
        .filter(|output| output.configured_size.is_some())
        .count();
    if configured_outputs == 0 {
        OVERLAY
            .state
            .mark_unavailable(OverlayUnavailableReason::NoDisplay);
        anyhow::bail!("no layer surface received a configure event");
    }
    dbg(&format!("configured outputs: {configured_outputs}"));
    state.topology_dirty = false;

    // A layer-shell surface is not fully initialized until the first buffer is
    // attached after configure. Commit one transparent buffer to every empty
    // output now, before entering the demand-driven loop; a cursor already
    // selected on an output can share this same first frame.
    redraw(&mut state, render, &shm, &qh)?;
    queue.roundtrip(&mut state)?;
    OVERLAY.state.mark_running();

    let mut last_tick = Instant::now();
    let mut frame_tick_needed = false;
    let mut startup = Some(first_command);
    loop {
        state.arrivals.prune_cancelled();
        let wait = {
            let guard = render.lock().unwrap();
            let Some(map) = guard.as_ref() else { break };
            next_wait(
                &map.cursors,
                frame_tick_needed || state.arrivals.pending(),
                state.topology_dirty,
            )
        };
        let first = match startup
            .take()
            .map(Ok)
            .unwrap_or_else(|| rx.recv_timeout(wait.duration()))
        {
            Ok(cmd) => Some(cmd),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let timeout = first.is_none();
        let now = Instant::now();
        let elapsed = now.duration_since(last_tick).as_secs_f64();
        last_tick = now;
        let frame = output_frame(&state);
        let (mut dirty, next_tick) = {
            let mut guard = render.lock().unwrap();
            let Some(map) = guard.as_mut() else { break };
            let frame_tick = matches!(wait, WlWait::Frame);
            let changed = overlay::process_render_wake(
                map,
                first,
                rx,
                elapsed,
                timeout && !frame_tick,
                frame_tick,
                Some((&mut state.arrivals, frame)),
            );
            (
                changed || (timeout && !matches!(wait, WlWait::Maintenance(_))),
                any_core_needs_frame_tick(&map.cursors),
            )
        };
        if timeout && matches!(wait, WlWait::Maintenance(_)) {
            dirty |= std::mem::take(&mut state.topology_dirty);
            queue.roundtrip(&mut state)?;
            ensure_output_resources(&mut state, &qh);
            dirty |= std::mem::take(&mut state.topology_dirty);
        }
        if dirty || frame_tick_needed || next_tick {
            redraw(&mut state, render, &shm, &qh)?;
            queue.roundtrip(&mut state)?;
        }
        frame_tick_needed = next_tick;
    }
    for output in state.outputs.values_mut() {
        output.destroy_surfaces();
    }
    queue.roundtrip(&mut state)?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WlWait {
    Frame,
    Deadline(Duration),
    Maintenance(Duration),
}

impl WlWait {
    fn duration(self) -> Duration {
        match self {
            Self::Frame => Duration::from_millis(16),
            Self::Deadline(timeout) | Self::Maintenance(timeout) => timeout,
        }
    }
}

const TOPOLOGY_MAINTENANCE_INTERVAL: Duration = Duration::from_secs(1);

fn next_wait(
    cores: &CursorMap<RenderStateCore>,
    frame_tick_needed: bool,
    topology_dirty: bool,
) -> WlWait {
    if topology_dirty {
        return WlWait::Maintenance(Duration::ZERO);
    }
    if frame_tick_needed || any_core_needs_frame_tick(cores) {
        return WlWait::Frame;
    }
    match earliest_idle_fade_wait(cores) {
        Some(wait) if wait <= TOPOLOGY_MAINTENANCE_INTERVAL => WlWait::Deadline(wait),
        _ => WlWait::Maintenance(TOPOLOGY_MAINTENANCE_INTERVAL),
    }
}

fn any_core_needs_frame_tick(cores: &CursorMap<RenderStateCore>) -> bool {
    cores.values().any(needs_frame_tick)
}

fn earliest_idle_fade_wait(cores: &CursorMap<RenderStateCore>) -> Option<Duration> {
    cores
        .values()
        .filter_map(RenderStateCore::idle_fade_wait)
        .min()
}

/// The shared frame-tick predicate, including resting motion (the float bob),
/// gated on a shown, placed cursor. Disabling a cursor cancels motion.
fn needs_frame_tick(core: &RenderStateCore) -> bool {
    core.visible && core.placed && core.needs_frame_tick()
}

fn redraw(
    state: &mut OverlayState,
    render: &Mutex<Option<RenderMap>>,
    shm: &WlShm,
    qh: &QueueHandle<OverlayState>,
) -> anyhow::Result<()> {
    let guard = render.lock().unwrap();
    let Some(render) = guard.as_ref() else {
        return Ok(());
    };
    let layouts: Vec<OutputLayout> = state
        .outputs
        .iter()
        .filter_map(|(&id, output)| output.layout(id))
        .collect();
    let cursor_positions = render
        .cursors
        .values()
        .filter(|core| core.is_revealed())
        .map(|core| core.pos);
    let (mut selected, mut targets) = frame_plan(
        &layouts,
        &state.painted_outputs,
        &state.initialized_outputs,
        cursor_positions,
    );
    // Each surface is a full-output buffer with full damage, so effects on the
    // cursor's own output are drawn and erased with no extra bookkeeping. A
    // trail or glow can spill onto a neighbouring output, though: paint those
    // outputs too, and record them as painted so they are cleared next frame.
    let effect_rects = render
        .cursors
        .values()
        .filter(|core| core.is_revealed())
        .filter_map(|core| core.effect_bounds());
    for id in effect_spill_outputs(&layouts, effect_rects) {
        if selected.insert(id) && !targets.iter().any(|target| target.id == id) {
            targets.push(FrameTarget { id });
        }
    }

    for target in targets {
        redraw_output(state, render, shm, qh, target, &layouts)?;
    }

    state.painted_outputs = selected;
    Ok(())
}

/// Global whole-pixel frame holding everything `cores` paint on `layout`.
fn cursors_tile(
    cores: &[(&CursorKey, &RenderStateCore)],
    layout: &OutputLayout,
) -> Option<ScreenFrame> {
    let frame = layout.frame();
    ScreenFrame::union(
        cores
            .iter()
            .filter_map(|(_, core)| core.paint_bounds(frame, 1.0, true)),
    )?
    .round_out_within(frame)
}

fn redraw_output(
    state: &mut OverlayState,
    render: &RenderMap,
    shm: &WlShm,
    qh: &QueueHandle<OverlayState>,
    target: FrameTarget,
    layouts: &[OutputLayout],
) -> anyhow::Result<()> {
    let Some((surface, layout)) = state
        .outputs
        .get(&target.id)
        .and_then(|output| Some((output.surface.clone()?, output.layout(target.id)?)))
    else {
        return Ok(());
    };
    let w = layout.width.max(1);
    let h = layout.height.max(1);
    let stride = w
        .checked_mul(4)
        .ok_or_else(|| anyhow::anyhow!("overlay row overflow"))?;
    let buffer = super::shm::Buffer::create(shm, qh, (wl_shm::Format::Argb8888, w, h, stride))?;
    let mut painted_positions = Vec::new();
    // HashMap iteration is intentionally normalized by key so overlapping
    // named cursors composite deterministically from frame to frame.
    let cores = visible_cores_for_output(&render.cursors, layouts, target.id);
    if let Some(tile) = cursors_tile(&cores, &layout) {
        let left = (tile.x - f64::from(layout.origin_x)) as u32;
        let top = (tile.y - f64::from(layout.origin_y)) as u32;
        let (tw, th) = (tile.width as u32, tile.height as u32);
        let mut pm = tiny_skia::Pixmap::new(tw, th)
            .ok_or_else(|| anyhow::anyhow!("cannot allocate {tw}x{th} overlay pixmap"))?;
        for (_, core) in cores {
            cursor_overlay::paint_cursor(&mut pm, core, tile.x, tile.y, None, 1.0);
            painted_positions.push(core.pos);
        }

        // CUA_OVERLAY_DEBUG=1 paints a 60x60 magenta square at the cursor's
        // current pos on top of the gradient arrow. Useful when validating
        // layer-shell visibility on a new compositor. The gradient arrow is
        // small at native scale and easy to miss in a screenshot, while the
        // magenta block is impossible to miss.
        if std::env::var_os("CUA_OVERLAY_DEBUG").is_some() {
            for &(cursor_x, cursor_y) in &painted_positions {
                let cx = (cursor_x - f64::from(layout.origin_x)) as i32 - left as i32;
                let cy = (cursor_y - f64::from(layout.origin_y)) as i32 - top as i32;
                let half = 30i32;
                for dy in -half..half {
                    for dx in -half..half {
                        let px = cx + dx;
                        let py = cy + dy;
                        if px < 0 || py < 0 || px >= tw as i32 || py >= th as i32 {
                            continue;
                        }
                        let off = ((py as usize) * (tw as usize) + (px as usize)) * 4;
                        pm.data_mut()[off] = 0xFF; // R
                        pm.data_mut()[off + 1] = 0x00; // G
                        pm.data_mut()[off + 2] = 0xFF; // B
                        pm.data_mut()[off + 3] = 0xFF; // A
                    }
                }
            }
        }
        buffer.paint_tile(pm.data_mut(), left, top, tw)?;
    }

    let buffer_id = buffer.object.id().protocol_id();
    dbg(&format!(
        "redraw output={} origin=({}, {}) w={w} h={h} stride={stride} buf_id={buffer_id} cursors={}",
        output_label(state, target.id),
        layout.origin_x,
        layout.origin_y,
        painted_positions.len(),
    ));
    let ready: Vec<CursorKey> = state
        .arrivals
        .moving
        .iter()
        .filter_map(|(key, arrival)| {
            let core = render.cursors.get(key)?;
            let on_output = arrival.x >= f64::from(layout.origin_x)
                && arrival.y >= f64::from(layout.origin_y)
                && arrival.x < f64::from(layout.origin_x) + f64::from(layout.width)
                && arrival.y < f64::from(layout.origin_y) + f64::from(layout.height);
            (on_output && arrived_at(core, arrival.x, arrival.y)).then(|| key.clone())
        })
        .collect();
    for key in ready {
        if let Some(arrival) = state.arrivals.moving.remove(&key) {
            if !arrival.frame.is_pending() {
                continue;
            }
            let callback = surface.frame(qh, arrival.frame.clone());
            if arrival.frame.arm(callback) {
                state.arrivals.frames.insert(key, arrival.frame);
            }
        }
    }
    surface.attach(Some(&buffer.object), 0, 0);
    // Damage both coordinate spaces. Some wlroots compositors otherwise leave
    // stale transparent frames behind while an animated cursor is moving.
    surface.damage(0, 0, w as i32, h as i32);
    surface.damage_buffer(0, 0, w as i32, h as i32);
    surface.commit();
    // Mark initialized only after the buffer attach + surface commit succeed.
    // An early return above leaves the output pending for the next plan.
    state.initialized_outputs.insert(target.id);
    state.pending_buffers.insert(buffer_id, buffer);
    Ok(())
}

fn output_label(state: &OverlayState, id: u32) -> String {
    state
        .outputs
        .get(&id)
        .and_then(|output| output.name.clone())
        .unwrap_or_else(|| format!("wl_output#{id}"))
}

// ── Wayland Dispatch impls ───────────────────────────────────────────────

impl Globals for OverlayState {
    fn global(&mut self, global: Global<'_, Self>) {
        global.bind_to(&mut self.compositor, 6);
        global.bind_to(&mut self.shm, 1);
        global.bind_to(&mut self.layer_shell, 4);
        global.bind_to(&mut self.xdg_output_manager, 3);
        if let Some(output) = global.bind_with(4, OutputData { id: global.name }) {
            self.outputs.insert(global.name, NativeOutput::new(output));
            self.topology_dirty = true;
        }
        ensure_output_resources(self, global.qh);
    }

    fn removed(&mut self, name: u32) {
        self.painted_outputs.remove(&name);
        self.initialized_outputs.remove(&name);
        if let Some(mut output) = self.outputs.remove(&name) {
            output.destroy_surfaces();
            // wl_output.release was added in v3. On an older generic
            // wlroots compositor, dropping the client proxy is the only
            // valid cleanup; issuing the newer request would be a
            // protocol error.
            if output.output.version() >= 3 {
                output.output.release();
            }
            self.topology_dirty = true;
        }
    }
}

client_state!(OverlayState);
ignore_events!(OverlayState: WlCompositor, WlShm, WlShmPool, WlSurface, WlRegion,
    ZxdgOutputManagerV1, ZwlrLayerShellV1);

impl Dispatch<WlOutput, OutputData> for OverlayState {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: <WlOutput as wayland_client::Proxy>::Event,
        data: &OutputData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wayland_client::protocol::wl_output;
        let Some(output) = state.outputs.get_mut(&data.id) else {
            return;
        };
        match event {
            wl_output::Event::Geometry { x, y, .. } => {
                state.topology_dirty |= output.wl_origin != Some((x, y));
                output.wl_origin = Some((x, y));
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } if width > 0 && height > 0 && super::connection::is_current_output_mode(flags) => {
                state.topology_dirty |= output.mode_size != Some((width as u32, height as u32));
                output.mode_size = Some((width as u32, height as u32));
            }
            wl_output::Event::Scale { factor } => {
                state.topology_dirty |= output.scale != factor.max(1);
                output.scale = factor.max(1);
            }
            wl_output::Event::Name { name } => {
                output.name = Some(name);
            }
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputV1, OutputData> for OverlayState {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: <ZxdgOutputV1 as Proxy>::Event,
        data: &OutputData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.get_mut(&data.id) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                state.topology_dirty |= output.logical_origin != Some((x, y));
                output.logical_origin = Some((x, y));
            }
            zxdg_output_v1::Event::LogicalSize { width, height } if width > 0 && height > 0 => {
                state.topology_dirty |= output.logical_size != Some((width as u32, height as u32));
                output.logical_size = Some((width as u32, height as u32));
            }
            zxdg_output_v1::Event::Name { name } => {
                output.name = Some(name);
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, LayerData> for OverlayState {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: <ZwlrLayerSurfaceV1 as wayland_client::Proxy>::Event,
        data: &LayerData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer.ack_configure(serial);
                if let Some(output) = state.outputs.get_mut(&data.id) {
                    output.closed = false;
                    let fallback = output.logical_size.or(output.mode_size).unwrap_or((1, 1));
                    let configured_size = (
                        if width > 0 { width } else { fallback.0 },
                        if height > 0 { height } else { fallback.1 },
                    );
                    // Each configure starts a new layer-surface buffer cycle.
                    // Queue exactly one matching clear/paint frame even when
                    // the compositor repeats the same logical size.
                    state.initialized_outputs.remove(&data.id);
                    state.topology_dirty = true;
                    output.configured_size = Some(configured_size);
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.painted_outputs.remove(&data.id);
                state.initialized_outputs.remove(&data.id);
                if let Some(output) = state.outputs.get_mut(&data.id) {
                    output.closed = true;
                    output.close_layer();
                    state.topology_dirty = true;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlBuffer, ()> for OverlayState {
    fn event(
        state: &mut Self,
        buffer: &WlBuffer,
        event: <WlBuffer as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wayland_client::protocol::wl_buffer;
        if matches!(event, wl_buffer::Event::Release) {
            state.pending_buffers.remove(&buffer.id().protocol_id());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cursor_overlay::CursorConfig;
    use std::sync::mpsc::sync_channel as bounded;
    fn render_map() -> RenderMap {
        RenderMap::new(CursorConfig::default(), Default::default())
    }
    fn cold_render() -> Mutex<Option<RenderMap>> {
        Mutex::new(Some(render_map()))
    }
    fn apply_keyed_command(
        render: &mut RenderMap,
        frame: Option<ScreenFrame>,
        key: CursorKey,
        cmd: OverlayCommand,
    ) -> bool {
        let (_tx, rx) = bounded(1);
        overlay::process_render_wake(
            render,
            Some(Command::Message(OverlayMsg::Cmd(KeyedOverlayCommand {
                key,
                cmd,
            }))),
            &rx,
            0.0,
            false,
            false,
            Some((&mut ArrivalRequests::default(), frame)),
        )
    }

    fn positioned_core() -> RenderStateCore {
        let mut core = RenderStateCore::new(CursorConfig::default());
        core.pos = (100.0, 100.0);
        core.placed = true;
        core.motion.idle_hide_ms = 1_000.0;
        core
    }

    fn three_monitor_layout() -> Vec<OutputLayout> {
        vec![
            // 1920x1080 logical laptop panel at 2x backing scale.
            OutputLayout {
                id: 1,
                origin_x: 0,
                origin_y: 0,
                width: 1920,
                height: 1080,
            },
            // 2560x1440 logical external display, raised above the laptop.
            OutputLayout {
                id: 2,
                origin_x: 1920,
                origin_y: -200,
                width: 2560,
                height: 1440,
            },
            // Fractionally scaled portrait display left of the laptop.
            OutputLayout {
                id: 3,
                origin_x: -1280,
                origin_y: 56,
                width: 1280,
                height: 1024,
            },
        ]
    }

    fn initialized(layouts: &[OutputLayout]) -> HashSet<u32> {
        layouts.iter().map(|layout| layout.id).collect()
    }

    #[test]
    fn selects_output_and_converts_global_to_output_local_coordinates() {
        let layouts = three_monitor_layout();
        assert_eq!(
            select_output(&layouts, 2500.0, 100.0),
            Some(SelectedOutput {
                id: 2,
                local_x: 580.0,
                local_y: 300.0,
            })
        );
        assert_eq!(
            select_output(&layouts, -1000.0, 256.0),
            Some(SelectedOutput {
                id: 3,
                local_x: 280.0,
                local_y: 200.0,
            })
        );
        assert_eq!(
            select_output(&layouts, 1919.0, 500.0).map(|output| output.id),
            Some(1)
        );
        assert_eq!(
            select_output(&layouts, 1920.0, 500.0).map(|output| output.id),
            Some(2)
        );
        assert_eq!(select_output(&layouts, 5000.0, 5000.0), None);
    }

    #[test]
    fn overlapping_outputs_use_the_same_deterministic_selection_for_compositing() {
        let layouts = vec![
            OutputLayout {
                id: 8,
                origin_x: 0,
                origin_y: 0,
                width: 1920,
                height: 1080,
            },
            OutputLayout {
                id: 4,
                origin_x: 0,
                origin_y: 0,
                width: 1920,
                height: 1080,
            },
        ];
        let mut core = positioned_core();
        core.pos = (400.0, 300.0);
        core.placed = true;
        let cores = CursorMap::from([("session".to_owned(), core)]);

        assert_eq!(select_output(&layouts, 400.0, 300.0).unwrap().id, 4);
        assert_eq!(visible_cores_for_output(&cores, &layouts, 4).len(), 1);
        assert!(visible_cores_for_output(&cores, &layouts, 8).is_empty());
    }

    #[test]
    fn a_cursor_tile_is_much_smaller_than_the_output() {
        let layout = three_monitor_layout()[0];
        let core = positioned_core();
        let key = "session".to_owned();
        let tile = cursors_tile(&[(&key, &core)], &layout).unwrap();
        assert!(tile.width * tile.height < 1920.0 * 1080.0 / 10.0);
    }

    /// Painting at the tile's origin rounds sub-pixel coordinates apart from
    /// the full-output paint, which moves an antialiased edge by at most one
    /// of its 16 coverage samples.
    const COVERAGE_SAMPLE: u8 = 17;

    fn assert_tile_matches_full_output(
        cores: &[(&CursorKey, &RenderStateCore)],
        layout: &OutputLayout,
    ) {
        let paint = |frame: ScreenFrame| {
            let mut pm = tiny_skia::Pixmap::new(frame.width as u32, frame.height as u32).unwrap();
            for (_, core) in cores {
                cursor_overlay::paint_cursor(&mut pm, core, frame.x, frame.y, None, 1.0);
            }
            pm
        };
        let output = layout.frame();
        let full = paint(output);
        let tile = cursors_tile(cores, layout).map(|frame| {
            let left = (frame.x - output.x) as u32;
            let top = (frame.y - output.y) as u32;
            (left, top, paint(frame))
        });
        let channels =
            |p: tiny_skia::PremultipliedColorU8| [p.red(), p.green(), p.blue(), p.alpha()];
        for (i, &pixel) in full.pixels().iter().enumerate() {
            let (x, y) = (i as u32 % layout.width, i as u32 / layout.width);
            let in_tile = tile.as_ref().and_then(|(left, top, pm)| {
                let (x, y) = (x.checked_sub(*left)?, y.checked_sub(*top)?);
                (x < pm.width()).then(|| pm.pixel(x, y))?
            });
            match in_tile {
                Some(tile_pixel) => assert!(
                    channels(tile_pixel)
                        .into_iter()
                        .zip(channels(pixel))
                        .all(|(a, b)| a.abs_diff(b) <= COVERAGE_SAMPLE),
                    "pixel ({x}, {y}): {tile_pixel:?} vs {pixel:?}"
                ),
                None => assert_eq!(pixel.alpha(), 0, "pixel ({x}, {y}) outside the tile"),
            }
        }
    }

    #[test]
    fn a_cursor_tile_holds_every_pixel_of_the_full_output_paint() {
        let layouts = [(1, -400), (2, 0)].map(|(id, origin_x)| OutputLayout {
            id,
            origin_x,
            origin_y: -100,
            width: 400,
            height: 300,
        });
        type Move = ((f64, f64), (f64, f64));
        let scenes: [&[Move]; 5] = [
            &[((-200.0, 50.0), (-397.0, 196.0))],
            &[((-397.0, -97.0), (-3.0, 196.0))],
            &[((200.0, 50.0), (6.0, 50.0))],
            &[((-200.0, 50.0), (-6.0, -96.0))],
            &[
                ((-370.0, -70.0), (-220.0, 30.0)),
                ((-30.0, 170.0), (-180.0, 60.0)),
            ],
        ];
        let (mut badges, mut effects, mut magnets, mut spills, mut pairs) = (0, 0, 0, 0, 0);
        for moves in scenes {
            let mut cores = CursorMap::default();
            for (i, &(from, (x, y))) in moves.iter().enumerate() {
                let mut core = positioned_core();
                core.pos = from;
                core.options_override = Some(cursor_overlay::CursorOptions::ALL_ON);
                core.badge_mode_override = Some(cursor_overlay::BadgeMode::Verbose);
                core.motion.style = cursor_overlay::MotionStyle::Magnetic;
                core.motion.effects = cursor_overlay::MotionEffects {
                    trail: Some(true),
                    glow: Some(true),
                    magnet: Some(true),
                    ripple: Some(true),
                    squish: Some(true),
                };
                for cmd in [
                    OverlayCommand::SetSessionLabel("a session with a long name".to_owned()),
                    OverlayCommand::MoveTo {
                        x,
                        y,
                        end_heading_radians: 0.0,
                        target: Some([x - 20.0, y - 10.0, 40.0, 20.0]),
                    },
                ] {
                    core.apply_command_base(cmd, false, false);
                }
                cores.insert(format!("session-{i}"), core);
            }
            for step in 0..80 {
                for (core, &(_, (x, y))) in cores.values_mut().zip(moves) {
                    if step == 50 {
                        core.apply_command_base(OverlayCommand::ClickPulse { x, y }, false, false);
                    }
                    core.tick_motion(1.0 / 60.0);
                }
                if step % 5 != 1 {
                    continue;
                }
                for layout in &layouts {
                    let visible = visible_cores_for_output(&cores, &layouts, layout.id);
                    pairs += usize::from(visible.len() == 2);
                    for (_, core) in &visible {
                        badges += usize::from(core.session_badge_is_visible());
                        effects += usize::from(core.effect_bounds().is_some());
                        magnets += usize::from(core.trajectory.as_ref().is_some_and(|traj| {
                            traj.snap_t
                                .is_some_and(|snap| (0.0..0.7).contains(&(core.motion_t - snap)))
                        }));
                        spills += usize::from(!output_contains(layout, core.pos.0, core.pos.1));
                    }
                    assert_tile_matches_full_output(&visible, layout);
                }
            }
        }
        assert!(badges > 0, "no frame showed the session badge");
        assert!(effects > 0, "no frame played a motion effect");
        assert!(magnets > 0, "no frame played the magnet effect");
        assert!(spills > 0, "no effect spilled onto the neighbouring output");
        assert!(pairs > 0, "no tile held two cursors");
    }

    #[test]
    fn a_cursor_on_a_monitor_left_of_the_origin_is_drawn_there() {
        // A left-hand monitor puts real cursor positions far below zero; they
        // must not be mistaken for the never-placed sentinel.
        let layouts = vec![
            OutputLayout {
                id: 3,
                origin_x: -3840,
                origin_y: 0,
                width: 3840,
                height: 2160,
            },
            OutputLayout {
                id: 4,
                origin_x: 0,
                origin_y: 0,
                width: 3840,
                height: 2160,
            },
        ];
        let mut core = positioned_core();
        core.pos = (-2220.0, 980.0);
        core.placed = true;
        let cores = CursorMap::from([("session".to_owned(), core)]);
        assert_eq!(visible_cores_for_output(&cores, &layouts, 3).len(), 1);
        assert!(visible_cores_for_output(&cores, &layouts, 4).is_empty());
        // And it paints there: a 160 px crop of the left monitor around it.
        let mut crop = tiny_skia::Pixmap::new(160, 160).unwrap();
        cursor_overlay::paint_cursor(&mut crop, &cores["session"], -2300.0, 900.0, None, 1.0);
        assert!(crop.pixels().iter().any(|pixel| pixel.alpha() > 0));
        let unplaced = CursorMap::from([(
            "session".to_owned(),
            RenderStateCore::new(CursorConfig::default()),
        )]);
        assert!(visible_cores_for_output(&unplaced, &layouts, 3).is_empty());
    }

    #[test]
    fn initial_configured_outputs_each_plan_one_transparent_frame() {
        let layouts = three_monitor_layout();
        let (selected, targets) = frame_plan(
            &layouts,
            &HashSet::new(),
            &HashSet::new(),
            std::iter::empty::<(f64, f64)>(),
        );

        assert!(selected.is_empty());
        assert_eq!(
            targets.iter().map(|target| target.id).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
    }

    #[test]
    fn initialized_stable_outputs_plan_no_idle_frame() {
        let layouts = three_monitor_layout();
        let (selected, targets) = frame_plan(
            &layouts,
            &HashSet::new(),
            &initialized(&layouts),
            std::iter::empty::<(f64, f64)>(),
        );

        assert!(selected.is_empty());
        assert!(targets.is_empty());
    }

    #[test]
    fn hotplugged_output_plans_one_initial_transparent_frame() {
        let layouts = three_monitor_layout();
        let already_initialized = HashSet::from([1, 2]);
        let (selected, targets) = frame_plan(
            &layouts,
            &HashSet::new(),
            &already_initialized,
            std::iter::empty::<(f64, f64)>(),
        );

        assert!(selected.is_empty());
        assert_eq!(targets, vec![FrameTarget { id: 3 }]);
    }

    #[test]
    fn selected_output_combines_initialization_and_cursor_paint_in_one_frame() {
        let layouts = three_monitor_layout();
        let already_initialized = HashSet::from([1, 3]);
        let (selected, targets) = frame_plan(
            &layouts,
            &HashSet::new(),
            &already_initialized,
            Some((2500.0, 100.0)),
        );

        assert_eq!(selected, HashSet::from([2]));
        assert_eq!(targets, vec![FrameTarget { id: 2 }]);
    }

    #[test]
    fn crossing_outputs_clears_the_old_surface_and_paints_the_new_one() {
        let layouts = three_monitor_layout();
        let painted = HashSet::from([1]);
        let (selected, targets) = frame_plan(
            &layouts,
            &painted,
            &initialized(&layouts),
            Some((2500.0, 100.0)),
        );

        assert_eq!(selected, HashSet::from([2]));
        assert_eq!(targets, vec![FrameTarget { id: 1 }, FrameTarget { id: 2 }]);
    }

    #[test]
    fn effects_spilling_across_an_output_edge_select_the_neighbour() {
        let layouts = three_monitor_layout();
        let first = layouts[0];
        let right_edge = f64::from(first.origin_x) + f64::from(first.width);
        let top = f64::from(first.origin_y);

        // A trail straddling the edge between output 1 and its neighbour.
        let straddle = [right_edge - 100.0, top + 10.0, 200.0, 50.0];
        assert_eq!(
            effect_spill_outputs(&layouts, Some(straddle)),
            HashSet::from([1, 2]),
            "the neighbour output must be painted too"
        );

        // An effect wholly inside output 1 touches no other output, and
        // degenerate rects touch nothing.
        let inside = [f64::from(first.origin_x) + 10.0, top + 10.0, 50.0, 50.0];
        assert_eq!(
            effect_spill_outputs(&layouts, Some(inside)),
            HashSet::from([first.id])
        );
        assert!(effect_spill_outputs(&layouts, Some([0.0, 0.0, 0.0, 0.0])).is_empty());
        assert!(effect_spill_outputs(&layouts, std::iter::empty()).is_empty());
    }

    #[test]
    fn hide_or_session_removal_clears_every_previously_painted_output() {
        let layouts = three_monitor_layout();
        let painted = HashSet::from([1, 2, 3]);
        let (selected, targets) = frame_plan(
            &layouts,
            &painted,
            &initialized(&layouts),
            std::iter::empty::<(f64, f64)>(),
        );

        assert!(selected.is_empty());
        assert_eq!(targets.len(), 3);
        assert_eq!(
            targets.iter().map(|target| target.id).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
    }

    #[test]
    fn fresh_sentinel_overlay_uses_only_topology_maintenance() {
        let layouts = three_monitor_layout();
        let core = RenderStateCore::new(CursorConfig::default());
        let cores = CursorMap::from([("default".to_owned(), core)]);
        assert_eq!(
            next_wait(&cores, false, false),
            WlWait::Maintenance(TOPOLOGY_MAINTENANCE_INTERVAL)
        );
        assert!(!any_core_needs_frame_tick(&cores));
        assert_eq!(
            next_wait(&cores, false, true),
            WlWait::Maintenance(Duration::ZERO)
        );
        assert!(frame_plan(
            &layouts,
            &HashSet::new(),
            &initialized(&layouts),
            std::iter::empty::<(f64, f64)>()
        )
        .1
        .is_empty());
    }

    #[test]
    fn stable_reduced_motion_overlay_sleeps_until_idle_fade_deadline() {
        let mut core = positioned_core();
        core.visual.reduced_motion = cursor_overlay::ReducedMotion::On;
        core.idle_secs = 0.25;
        let cores = CursorMap::from([("cursor-a".to_owned(), core)]);
        assert_eq!(
            next_wait(&cores, false, false),
            WlWait::Deadline(Duration::from_millis(750))
        );
        assert!(!any_core_needs_frame_tick(&cores));
    }

    // Before the shared predicate, a settled Wayland cursor slept until its
    // idle-fade deadline and its resting bob froze mid-swing. The bob is
    // `cursor.float` (on by default); with it off the cursor rests still.
    #[test]
    fn stable_visible_overlay_keeps_frame_cadence_for_resting_motion() {
        let mut core = positioned_core();
        core.options_override = Some(cursor_overlay::CursorOptions::NONE);
        assert!(!core.has_resting_motion());
        core.options_override = Some(cursor_overlay::CursorOptions::default());
        core.idle_secs = 0.25;
        core.pos = (-1.0e9, -1.0e9);
        assert!(needs_frame_tick(&core));
        core.placed = false;
        assert!(!needs_frame_tick(&core));
        core.placed = true;
        assert!(core.has_resting_motion());
        let mut cores = CursorMap::from([("cursor-a".to_owned(), core)]);
        assert_eq!(next_wait(&cores, false, false), WlWait::Frame);

        // Hidden cursors never tick, even with resting motion enabled.
        cores.get_mut("cursor-a").unwrap().visible = false;
        assert!(!any_core_needs_frame_tick(&cores));
    }

    // Mirrors the hosted `wayland_overlay_quiesces_and_recovers_after_capture_
    // and_cursor_activity` certification: a never-hiding cursor rests still,
    // so the overlay parks on topology maintenance instead of redrawing.
    #[test]
    fn never_hiding_resting_overlay_parks_on_maintenance() {
        let mut core = positioned_core();
        core.motion.idle_hide_ms = 0.0;
        let cores = CursorMap::from([("cursor-a".to_owned(), core)]);
        assert!(!any_core_needs_frame_tick(&cores));
        assert_eq!(
            next_wait(&cores, false, false),
            WlWait::Maintenance(TOPOLOGY_MAINTENANCE_INTERVAL)
        );
    }

    #[test]
    fn first_positioned_command_seeds_inside_the_output_frame() {
        let mut render = render_map();
        let frame = Some(ScreenFrame::new(0.0, 0.0, 1920.0, 1080.0));
        assert!(apply_keyed_command(
            &mut render,
            frame,
            "session-a".to_owned(),
            OverlayCommand::MoveTo {
                x: 50.0,
                y: 50.0,
                end_heading_radians: 0.0,
                target: None,
            },
        ));
        let core = &render.cursors["session-a"];
        assert_eq!(core.pos, (2.0, 2.0));
        assert!(core.trajectory.is_some());
    }

    #[test]
    fn animation_and_fade_use_frame_cadence() {
        let mut core = positioned_core();
        core.click_t = Some(0.0);
        assert!(needs_frame_tick(&core));
        let mut cores = CursorMap::from([("cursor-a".to_owned(), core)]);
        assert_eq!(next_wait(&cores, false, false), WlWait::Frame);

        let core = cores.get_mut("cursor-a").unwrap();
        core.click_t = None;
        core.idle_secs = 1.0;
        core.idle_alpha = 1.0;
        assert!(needs_frame_tick(core));
        assert_eq!(next_wait(&cores, false, false), WlWait::Frame);
    }

    #[test]
    fn hidden_and_disabled_state_quiesces_deterministically() {
        let mut core = positioned_core();
        core.click_t = Some(0.25);
        core.visible = false;
        let mut render = render_map();
        render.cursors.insert("hidden".into(), core);
        apply_keyed_command(
            &mut render,
            None,
            "hidden".into(),
            OverlayCommand::SetEnabled(false),
        );
        let core = render.cursors.swap_remove("hidden").unwrap();
        assert!(core.click_t.is_none());
        assert!(core.trajectory.is_none());
        let cores = CursorMap::from([("cursor-a".to_owned(), core)]);
        assert_eq!(
            next_wait(&cores, false, false),
            WlWait::Maintenance(TOPOLOGY_MAINTENANCE_INTERVAL)
        );
    }

    fn snap_command(key: &str) -> Command {
        Command::Message(OverlayMsg::Cmd(KeyedOverlayCommand {
            key: key.to_owned(),
            cmd: OverlayCommand::SnapTo {
                x: 100.0,
                y: 100.0,
                heading_radians: None,
            },
        }))
    }

    #[test]
    fn cold_remove_suppresses_stale_commands_without_renderer_startup() {
        let (tx, rx) = bounded(8);
        tx.send(Command::Message(OverlayMsg::Revive("session-a".to_owned())))
            .unwrap();
        tx.send(Command::Message(OverlayMsg::Remove("session-a".to_owned())))
            .unwrap();
        tx.send(snap_command("session-a")).unwrap();
        drop(tx);

        let cold = cold_render();
        assert!(wait_for_renderer_command(&rx, &cold).is_none());
        let render = cold.into_inner().unwrap().unwrap();
        assert!(render.ended.contains("session-a"));
        assert!(!render.cursors.contains_key("session-a"));
    }

    fn cold_metadata(key: &str) -> Vec<Command> {
        use cursor_overlay::CursorAction;
        [
            OverlayCommand::SetSessionLabel("Synthetic session".into()),
            OverlayCommand::SetEnabled(true),
            OverlayCommand::PinAbove(42),
            OverlayCommand::SetPressed(false),
            OverlayCommand::BeginAction {
                action: CursorAction::Observe,
                delivery: None,
                target: None,
            },
            OverlayCommand::EndAction(CursorAction::Observe),
            OverlayCommand::BeginAction {
                action: CursorAction::Drag,
                delivery: None,
                target: None,
            },
            OverlayCommand::EndAction(CursorAction::Drag),
        ]
        .into_iter()
        .map(|cmd| {
            Command::Message(OverlayMsg::Cmd(KeyedOverlayCommand {
                key: key.to_owned(),
                cmd,
            }))
        })
        .collect()
    }

    #[test]
    fn cold_observation_and_refused_action_metadata_never_connects_to_wayland() {
        for end_session in [false, true] {
            let (tx, rx) = bounded(16);
            for command in cold_metadata("session-a") {
                tx.send(command).unwrap();
            }
            if end_session {
                tx.send(Command::Message(OverlayMsg::Remove("session-a".to_owned())))
                    .unwrap();
            }
            drop(tx);
            // The real owner must finish without connecting, even when the
            // process exits with observation/action metadata still queued.
            assert!(owner_thread(rx, &cold_render()).is_ok());
        }
    }

    #[test]
    fn cold_metadata_is_retained_before_first_positioned_command() {
        let (tx, rx) = bounded(16);
        for command in cold_metadata("session-a") {
            tx.send(command).unwrap();
        }
        tx.send(snap_command("session-a")).unwrap();
        tx.send(Command::Message(OverlayMsg::Remove("session-a".to_owned())))
            .unwrap();
        drop(tx);
        let cold = cold_render();
        assert!(matches!(
            wait_for_renderer_command(&rx, &cold),
            Some(Command::Message(OverlayMsg::Cmd(KeyedOverlayCommand {
                cmd: OverlayCommand::SnapTo { .. },
                ..
            })))
        ));
        let render = cold.into_inner().unwrap().unwrap();
        let core = render.cursors.get("session-a").unwrap();
        assert_eq!(core.session_label.as_deref(), Some("Synthetic session"));
        assert!(!core.placed);

        assert!(matches!(
            rx.try_recv(),
            Ok(Command::Message(OverlayMsg::Remove(key))) if key == "session-a"
        ));
    }

    #[test]
    fn cold_revive_allows_startup_and_preserves_other_tombstones_and_queue_order() {
        let (tx, rx) = bounded(8);
        tx.send(Command::Message(OverlayMsg::Remove("session-a".to_owned())))
            .unwrap();
        tx.send(Command::Message(OverlayMsg::Remove("session-b".to_owned())))
            .unwrap();
        tx.send(snap_command("session-a")).unwrap();
        tx.send(Command::Message(OverlayMsg::Revive("session-a".to_owned())))
            .unwrap();
        tx.send(snap_command("session-a")).unwrap();
        tx.send(Command::Message(OverlayMsg::Remove("session-a".to_owned())))
            .unwrap();
        tx.send(snap_command("session-a")).unwrap();
        drop(tx);

        let cold = cold_render();
        assert!(matches!(
            wait_for_renderer_command(&rx, &cold),
            Some(Command::Message(OverlayMsg::Cmd(KeyedOverlayCommand { key, .. }))) if key == "session-a"
        ));
        let render = cold.into_inner().unwrap().unwrap();
        assert!(!render.ended.contains("session-a"));
        assert!(render.ended.contains("session-b"));
        // Startup must not consume the later Remove or reorder it behind the
        // stale command. The active loop receives both in their original order.
        assert!(matches!(
            rx.try_recv(),
            Ok(Command::Message(OverlayMsg::Remove(key))) if key == "session-a"
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(Command::Message(OverlayMsg::Cmd(KeyedOverlayCommand { key, .. }))) if key == "session-a"
        ));
    }

    #[test]
    fn cold_fresh_key_starts_with_ended_session_still_suppressed() {
        let (tx, rx) = bounded(4);
        tx.send(Command::Message(OverlayMsg::Remove("session-a".to_owned())))
            .unwrap();
        tx.send(snap_command("session-a")).unwrap();
        tx.send(snap_command("session-b")).unwrap();
        drop(tx);

        let cold = cold_render();
        let Some(Command::Message(OverlayMsg::Cmd(KeyedOverlayCommand { key, cmd }))) =
            wait_for_renderer_command(&rx, &cold)
        else {
            panic!("fresh session should start the renderer");
        };
        assert_eq!(key, "session-b");
        let mut render = cold.into_inner().unwrap().unwrap();
        assert!(apply_keyed_command(&mut render, None, key, cmd,));
        assert!(render.cursors.contains_key("session-b"));
        let Command::Message(OverlayMsg::Cmd(KeyedOverlayCommand { key, cmd })) =
            snap_command("session-a")
        else {
            unreachable!();
        };
        assert!(!apply_keyed_command(&mut render, None, key, cmd,));
        assert!(!render.cursors.contains_key("session-a"));
    }

    #[test]
    fn cold_channel_close_exits_owner_without_wayland() {
        let (tx, rx) = bounded(4);
        tx.send(Command::Message(OverlayMsg::Remove("session-a".to_owned())))
            .unwrap();
        tx.send(Command::Message(OverlayMsg::Revive("session-a".to_owned())))
            .unwrap();
        drop(tx);
        assert!(owner_thread(rx, &cold_render()).is_ok());
    }

    /// A layer-shell compositor with one 1280x720 output. Reports whether each
    /// frame committed to the overlay's surface has a painted pixel, until the
    /// client disconnects.
    fn serve_layer_shell(
        mut stream: std::os::unix::net::UnixStream,
        frames: &std::sync::mpsc::Sender<bool>,
    ) {
        use super::super::cua_compositor_capture::recv_with_fd;
        use super::super::fake_pointer::{global_event, message, word};
        use std::io::Write;
        use std::os::fd::AsRawFd;

        const GLOBALS: [(&str, u32); 4] = [
            ("wl_compositor", 6),
            ("wl_shm", 1),
            ("zwlr_layer_shell_v1", 4),
            ("wl_output", 4),
        ];
        let words = |words: &[u32]| -> Vec<u8> {
            words.iter().flat_map(|word| word.to_ne_bytes()).collect()
        };
        let mut objects = HashMap::from([(1, "wl_display")]);
        let mut files = HashMap::new();
        let (mut received, mut pending) = (Vec::new(), Vec::new());
        let (mut fd, mut attached, mut layer_surface) = (None, 0, 0);
        let mut chunk = [0u8; 4096];
        loop {
            while received.len() < 8 || received.len() < (word(&received, 1) >> 16) as usize {
                match recv_with_fd(stream.as_raw_fd(), &mut chunk) {
                    Ok((0, _)) | Err(_) => return,
                    Ok((read, sent)) => {
                        received.extend_from_slice(&chunk[..read]);
                        fd = sent.or(fd);
                    }
                }
            }
            let size = (word(&received, 1) >> 16) as usize;
            let request: Vec<u8> = received.drain(..size).collect();
            let object = word(&request, 0);
            let arg = |index: usize| word(&request, index + 2);
            match (objects.get(&object).copied(), word(&request, 1) & 0xffff) {
                (Some("wl_display"), 0) => {
                    pending.extend(message(arg(0), 0, &words(&[0])));
                    pending.extend(message(1, 1, &words(&[arg(0)])));
                    if stream.write_all(&pending).is_err() {
                        return;
                    }
                    pending.clear();
                }
                (Some("wl_display"), 1) => {
                    objects.insert(arg(0), "wl_registry");
                    for (name, (interface, version)) in (1..).zip(GLOBALS) {
                        pending.extend(global_event(arg(0), name, interface, version));
                    }
                }
                (Some("wl_registry"), 0) => {
                    let id = word(&request, size / 4 - 1);
                    let interface = GLOBALS[arg(0) as usize - 1].0;
                    objects.insert(id, interface);
                    if interface == "wl_output" {
                        pending.extend(message(id, 1, &words(&[1, 1280, 720, 60_000])));
                        pending.extend(message(id, 2, &[]));
                    }
                }
                (Some("wl_compositor"), 0) => {
                    objects.insert(arg(0), "wl_surface");
                }
                (Some("zwlr_layer_shell_v1"), 0) => layer_surface = arg(0),
                (Some("wl_shm"), 0) => {
                    objects.insert(arg(0), "wl_shm_pool");
                    files.insert(arg(0), std::fs::File::from(fd.take().unwrap()));
                }
                (Some("wl_shm_pool"), 0) => {
                    let file = files.remove(&object).unwrap();
                    files.insert(arg(0), file);
                }
                (Some("wl_surface"), 1) => attached = arg(0),
                // The first commit has no buffer and asks for a size.
                (Some("wl_surface"), 6) if attached == 0 => {
                    pending.extend(message(layer_surface, 0, &words(&[1, 1280, 720])));
                }
                (Some("wl_surface"), 6) => {
                    let file = files.remove(&attached).unwrap();
                    let _ = frames.send(has_painted_pixel(&file));
                    pending.extend(message(attached, 0, &[]));
                }
                _ => {}
            }
        }
    }

    /// Unpainted pixels were never written, so only painted ones take space.
    fn has_painted_pixel(file: &std::fs::File) -> bool {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::FileExt;
        // SAFETY: seeks a descriptor this function borrows.
        let start = unsafe { libc::lseek(file.as_raw_fd(), 0, libc::SEEK_DATA) };
        let mut pixels = vec![0; file.metadata().unwrap().len() as usize];
        start >= 0
            && file
                .read_at(&mut pixels, start as u64)
                .is_ok_and(|read| pixels[..read].iter().any(|byte| *byte != 0))
    }

    #[test]
    fn a_disabled_overlay_clears_and_parks_then_paints_every_frame_of_the_next_glide() {
        // The renderer reports to this process's one overlay host.
        const CHILD: &str = "CUA_TEST_RE_ENABLED_OVERLAY";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "wayland::overlay::tests::a_disabled_overlay_clears_and_parks_then_paints_every_frame_of_the_next_glide",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            return;
        }
        let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        let (sender, frames) = std::sync::mpsc::channel();
        let compositor = std::thread::spawn(move || serve_layer_shell(server, &sender));
        let command = |cmd| {
            Command::Message(OverlayMsg::Cmd(KeyedOverlayCommand {
                key: "agent".into(),
                cmd,
            }))
        };
        let glide = move |x, y| {
            command(OverlayCommand::MoveTo {
                x,
                y,
                end_heading_radians: std::f64::consts::FRAC_PI_4,
                target: None,
            })
        };
        let mut render = render_map();
        let motion = cursor_overlay::MotionConfig {
            glide_duration_ms: 700.0,
            idle_hide_ms: 0.0,
            ..Default::default()
        };
        render.apply_command("agent".into(), OverlayCommand::SetMotion(motion));
        let (commands, rx) = bounded(16);
        let owner = std::thread::spawn(move || {
            render_on(
                Connection::from_socket(client).unwrap(),
                glide(500.0, 360.0),
                &rx,
                &Mutex::new(Some(render)),
            )
        });
        // The frames up to the first half second without one: it parked.
        let until_parked = || -> Vec<bool> {
            let next = || frames.recv_timeout(Duration::from_millis(500)).ok();
            let frames: Vec<bool> = std::iter::from_fn(next).take(1_000).collect();
            assert!(frames.len() < 1_000, "the overlay never parks");
            frames
        };

        assert_eq!(until_parked().last(), Some(&true), "the first glide");
        commands
            .send(command(OverlayCommand::SetEnabled(false)))
            .unwrap();
        assert_eq!(until_parked(), [false], "one frame clears the output");

        commands
            .send(command(OverlayCommand::SetEnabled(true)))
            .unwrap();
        commands.send(glide(900.0, 600.0)).unwrap();
        let resumed = until_parked();
        assert!(resumed.len() > 5, "the glide took {} frames", resumed.len());
        assert!(resumed.iter().all(|painted| *painted), "{resumed:?}");
        drop(commands);
        owner.join().unwrap().unwrap();
        compositor.join().unwrap();
    }

    #[test]
    fn named_cursors_render_on_independent_outputs_and_removal_clears_only_one() {
        let mut render = render_map();
        assert!(apply_keyed_command(
            &mut render,
            None,
            "session-a".to_owned(),
            OverlayCommand::SnapTo {
                x: 100.0,
                y: 100.0,
                heading_radians: None,
            },
        ));
        assert!(apply_keyed_command(
            &mut render,
            None,
            "session-b".to_owned(),
            OverlayCommand::SnapTo {
                x: 2500.0,
                y: 100.0,
                heading_radians: None,
            },
        ));
        assert_eq!(render.cursors["session-a"].cfg.cursor_id, "session-a");
        assert_eq!(render.cursors["session-b"].cfg.cursor_id, "session-b");

        let layouts = three_monitor_layout();
        assert_eq!(
            visible_cores_for_output(&render.cursors, &layouts, 1)
                .into_iter()
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>(),
            vec!["session-a"]
        );
        assert_eq!(
            visible_cores_for_output(&render.cursors, &layouts, 2)
                .into_iter()
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>(),
            vec!["session-b"]
        );
        let (painted, targets) = frame_plan(
            &layouts,
            &HashSet::new(),
            &initialized(&layouts),
            render
                .cursors
                .values()
                .filter(|core| core.placed)
                .map(|core| core.pos),
        );
        assert_eq!(painted, HashSet::from([1, 2]));
        assert_eq!(targets, vec![FrameTarget { id: 1 }, FrameTarget { id: 2 }]);

        assert!(render.remove("session-a".to_owned()).is_dirty());
        assert!(!render.cursors.contains_key("session-a"));
        assert!(render.cursors.contains_key("session-b"));
        assert!(visible_cores_for_output(&render.cursors, &layouts, 1).is_empty());
        assert_eq!(
            visible_cores_for_output(&render.cursors, &layouts, 2)
                .into_iter()
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>(),
            vec!["session-b"]
        );
        let (selected, targets) = frame_plan(
            &layouts,
            &painted,
            &initialized(&layouts),
            render
                .cursors
                .values()
                .filter(|core| core.placed)
                .map(|core| core.pos),
        );
        assert_eq!(selected, HashSet::from([2]));
        assert_eq!(targets, vec![FrameTarget { id: 1 }, FrameTarget { id: 2 }]);

        // A queued command cannot resurrect an ended named session.
        assert!(!apply_keyed_command(
            &mut render,
            None,
            "session-a".to_owned(),
            OverlayCommand::SnapTo {
                x: 200.0,
                y: 200.0,
                heading_radians: None,
            },
        ));
        assert!(!render.cursors.contains_key("session-a"));

        render.revive("session-a".to_owned());
        assert!(!render.ended.contains("session-a"));
        assert!(apply_keyed_command(
            &mut render,
            None,
            "session-a".to_owned(),
            OverlayCommand::SnapTo {
                x: 200.0,
                y: 200.0,
                heading_radians: None,
            },
        ));
        assert!(render.cursors.contains_key("session-a"));
    }

    #[test]
    fn named_cursors_schedule_animation_and_idle_deadlines_independently() {
        let mut idle = positioned_core();
        idle.visual.reduced_motion = cursor_overlay::ReducedMotion::On;
        idle.idle_secs = 0.25;
        let mut animated = positioned_core();
        animated.visual.reduced_motion = cursor_overlay::ReducedMotion::On;
        animated.motion.idle_hide_ms = 4_000.0;
        animated.click_t = Some(0.0);
        let mut cores =
            CursorMap::from([("idle".to_owned(), idle), ("animated".to_owned(), animated)]);

        assert_eq!(next_wait(&cores, false, false), WlWait::Frame);
        cores.get_mut("animated").unwrap().click_t = None;
        assert_eq!(
            next_wait(&cores, false, false),
            WlWait::Deadline(Duration::from_millis(750))
        );
    }

    #[test]
    fn maintenance_scheduler_wakes_immediately_on_command_arrival() {
        let (tx, rx) = bounded(1);
        tx.send(Command::Message(OverlayMsg::Remove("test".to_owned())))
            .unwrap();
        assert!(matches!(
            rx.recv_timeout(WlWait::Maintenance(Duration::from_secs(1)).duration()),
            Ok(Command::Message(OverlayMsg::Remove(key))) if key == "test"
        ));
    }
}

#[cfg(test)]
mod click_arrival_tests {
    use super::*;
    use cursor_overlay::CursorConfig;

    #[test]
    fn animation_has_intermediate_positions_and_exact_hotspot_arrival() {
        let mut core = RenderStateCore::new(CursorConfig::default());
        core.motion.glide_duration_ms = 650.0;
        core.apply_command_base(
            OverlayCommand::SnapTo {
                x: 100.0,
                y: 100.0,
                heading_radians: None,
            },
            false,
            false,
        );
        core.apply_command_base(
            OverlayCommand::MoveTo {
                x: 700.0,
                y: 350.0,
                end_heading_radians: std::f64::consts::FRAC_PI_4,
                target: None,
            },
            false,
            false,
        );
        assert!(!arrived_at(&core, 700.0, 350.0));
        let start = core.pos;
        core.tick_motion(0.2);
        assert_ne!(core.pos, start);
        assert!(!arrived_at(&core, 700.0, 350.0));
        for _ in 0..1200 {
            core.tick_motion(0.01);
            if arrived_at(&core, 700.0, 350.0) {
                break;
            }
        }
        assert!(
            arrived_at(&core, 700.0, 350.0),
            "position {:?}, heading {}, moving {}",
            core.pos,
            core.heading,
            core.is_moving()
        );
        assert!(!arrived_at(&core, 701.0, 350.0));
    }

    #[test]
    fn reduced_motion_snap_still_requires_exact_hotspot() {
        let mut core = RenderStateCore::new(CursorConfig::default());
        core.visual.reduced_motion = cursor_overlay::ReducedMotion::On;
        let heading = std::f64::consts::FRAC_PI_4;
        let (x, y) = cursor_overlay::anchor_for_pointer(700.0, 350.0, heading);
        core.apply_command_base(
            OverlayCommand::SnapTo {
                x,
                y,
                heading_radians: Some(heading),
            },
            false,
            false,
        );
        assert!(arrived_at(&core, 700.0, 350.0));
    }

    #[tokio::test]
    async fn acknowledged_arrival_completes() {
        let (done, arrived) = tokio::sync::oneshot::channel();
        done.send(()).unwrap();
        assert!(wait_for_arrival(arrived, Duration::from_secs(1))
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn stalled_renderer_refuses_input_after_timeout() {
        let (done, arrived) = tokio::sync::oneshot::channel::<()>();
        let error = wait_for_arrival(arrived, Duration::ZERO).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "Wayland cursor arrival timed out; click not sent"
        );
        drop(done);
    }

    #[tokio::test]
    async fn lost_renderer_cancels_arrival_instead_of_authorizing_input() {
        let (done, arrived) = tokio::sync::oneshot::channel::<()>();
        drop(done);
        let error = wait_for_arrival(arrived, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Wayland cursor arrival cancelled; click not sent"
        );
    }
    fn request(key: &str) -> (Arc<ArrivalFrame>, tokio::sync::oneshot::Receiver<()>) {
        let (done, arrived) = tokio::sync::oneshot::channel();
        (Arc::new(ArrivalFrame::new(key.to_owned(), done)), arrived)
    }

    #[tokio::test]
    async fn replacing_a_click_cancels_the_previous_request_immediately() {
        let mut requests = ArrivalRequests::default();
        let (first, first_wait) = request("agent");
        let (second, mut second_wait) = request("agent");
        requests.replace(
            "agent".into(),
            Arrival {
                x: 1.0,
                y: 2.0,
                frame: first.clone(),
            },
        );
        requests.replace(
            "agent".into(),
            Arrival {
                x: 3.0,
                y: 4.0,
                frame: second.clone(),
            },
        );
        assert_eq!(
            wait_for_arrival(first_wait, Duration::from_secs(1))
                .await
                .unwrap_err()
                .to_string(),
            "Wayland cursor arrival cancelled; click not sent"
        );
        assert!(!first.is_pending());
        assert!(matches!(
            second_wait.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert!(second.is_pending());
    }

    #[tokio::test]
    async fn dropping_the_renderer_cancels_its_pending_click() {
        let (frame, arrived) = request("agent");
        let mut requests = ArrivalRequests::default();
        requests.replace(
            "agent".into(),
            Arrival {
                x: 1.0,
                y: 2.0,
                frame,
            },
        );
        drop(requests);
        assert!(wait_for_arrival(arrived, Duration::from_secs(1))
            .await
            .unwrap_err()
            .to_string()
            .contains("cancelled"));
    }

    fn callback_peer() -> (
        Connection,
        wayland_client::EventQueue<OverlayState>,
        std::os::unix::net::UnixStream,
        OverlayState,
    ) {
        let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let queue = connection.new_event_queue::<OverlayState>();
        let state = OverlayState::new();
        (connection, queue, server, state)
    }

    fn arm_callback(
        connection: &Connection,
        queue: &wayland_client::EventQueue<OverlayState>,
        server: &mut std::os::unix::net::UnixStream,
        state: &mut OverlayState,
        frame: &Arc<ArrivalFrame>,
    ) -> WlCallback {
        use std::io::Read;
        let callback = connection.display().sync(&queue.handle(), frame.clone());
        assert!(frame.arm(callback.clone()));
        state
            .arrivals
            .frames
            .insert(frame.key.clone(), frame.clone());
        connection.flush().unwrap();
        let mut request = [0_u8; 12];
        server.read_exact(&mut request).unwrap();
        assert_eq!(
            u32::from_ne_bytes(request[8..12].try_into().unwrap()),
            callback.id().protocol_id()
        );
        callback
    }

    fn send_done(server: &mut std::os::unix::net::UnixStream, callback: &WlCallback) {
        use std::io::Write;
        let id = callback.id().protocol_id();
        // Actual wl_callback.done destructor event, followed by wl_display.delete_id.
        for word in [id, 12 << 16, 0, 1, (12 << 16) | 1, id] {
            server.write_all(&word.to_ne_bytes()).unwrap();
        }
    }

    #[tokio::test]
    async fn sustained_callbacks_destroy_protocol_objects_and_return_to_baseline() {
        let (connection, mut queue, mut server, mut state) = callback_peer();
        for _ in 0..64 {
            let (frame, arrived) = request("agent");
            let callback = arm_callback(&connection, &queue, &mut server, &mut state, &frame);
            send_done(&mut server, &callback);
            queue.blocking_dispatch(&mut state).unwrap();
            assert!(wait_for_arrival(arrived, Duration::from_secs(1))
                .await
                .is_ok());
            assert!(!callback.is_alive());
            assert!(connection.backend().info(callback.id()).is_err());
            assert!(!state.arrivals.pending());
        }
    }

    #[tokio::test]
    async fn stalled_renderer_timeout_cleans_callback_and_cannot_authorize_a_later_click() {
        let (connection, mut queue, mut server, mut state) = callback_peer();
        let (first, first_wait) = request("agent");
        let old_callback = arm_callback(&connection, &queue, &mut server, &mut state, &first);
        let guard = CancelArrivalOnDrop(Arc::downgrade(&first));
        assert!(wait_for_arrival(first_wait, Duration::ZERO)
            .await
            .unwrap_err()
            .to_string()
            .contains("timed out"));
        drop(guard);
        assert!(!old_callback.is_alive());
        state.arrivals.prune_cancelled();
        assert!(!state.arrivals.pending());

        let (second, mut second_wait) = request("agent");
        let new_callback = arm_callback(&connection, &queue, &mut server, &mut state, &second);
        send_done(&mut server, &old_callback);
        queue.blocking_dispatch(&mut state).unwrap();
        assert!(matches!(
            second_wait.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert!(new_callback.is_alive());
        assert!(state.arrivals.pending());
        send_done(&mut server, &new_callback);
        queue.blocking_dispatch(&mut state).unwrap();
        assert!(wait_for_arrival(second_wait, Duration::from_secs(1))
            .await
            .is_ok());
        assert!(!new_callback.is_alive());
        assert!(!state.arrivals.pending());
    }

    #[tokio::test]
    async fn a_late_callback_for_a_replaced_generation_cannot_complete_the_new_one() {
        let mut requests = ArrivalRequests::default();
        let (old, old_wait) = request("agent");
        requests.frames.insert("agent".into(), old.clone());
        let (new, mut new_wait) = request("agent");
        requests.replace(
            "agent".into(),
            Arrival {
                x: 3.0,
                y: 4.0,
                frame: new.clone(),
            },
        );
        requests.frames.insert("agent".into(), new.clone());
        requests.complete(&old);
        assert!(wait_for_arrival(old_wait, Duration::from_secs(1))
            .await
            .is_err());
        assert!(matches!(
            new_wait.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert!(requests.pending());
        requests.complete(&new);
        assert!(wait_for_arrival(new_wait, Duration::from_secs(1))
            .await
            .is_ok());
        requests.moving.remove("agent");
        assert!(!requests.pending());
    }

    #[tokio::test]
    async fn suppressed_cursor_skips_arrival_and_allows_input() {
        animate_and_wait(String::new(), 10.0, 20.0).await.unwrap();
    }

    #[test]
    fn overlay_output_ignores_non_current_modes() {
        use std::io::{Read, Write};

        let (connection, mut queue, mut server, mut state) = callback_peer();
        let qh = queue.handle();
        let registry = connection.display().get_registry(&qh, ());
        let reg_id = registry.id().protocol_id();
        let mut global = Vec::new();
        global.extend_from_slice(&1u32.to_ne_bytes());
        global.extend_from_slice(&10u32.to_ne_bytes());
        global.extend_from_slice(b"wl_output\0\0\0");
        global.extend_from_slice(&4u32.to_ne_bytes());
        let size = (8 + global.len()) as u32;
        server.write_all(&reg_id.to_ne_bytes()).unwrap();
        server.write_all(&(size << 16).to_ne_bytes()).unwrap();
        server.write_all(&global).unwrap();
        connection.flush().unwrap();
        let mut req = [0u8; 12];
        server.read_exact(&mut req).unwrap();
        queue.blocking_dispatch(&mut state).unwrap();

        let out_id = state.outputs[&1].output.id().protocol_id();
        state.topology_dirty = false;
        let send_mode =
            |server: &mut std::os::unix::net::UnixStream, flags: u32, w: i32, h: i32| {
                server.write_all(&out_id.to_ne_bytes()).unwrap();
                server
                    .write_all(&((24u32 << 16) | 1).to_ne_bytes())
                    .unwrap();
                server.write_all(&flags.to_ne_bytes()).unwrap();
                server.write_all(&w.to_ne_bytes()).unwrap();
                server.write_all(&h.to_ne_bytes()).unwrap();
                server.write_all(&60_000i32.to_ne_bytes()).unwrap();
            };
        send_mode(&mut server, 0x2, 1920, 1080);
        send_mode(&mut server, 0x1 | 0x2, 1366, 768);
        send_mode(&mut server, 0, 640, 480);
        queue.blocking_dispatch(&mut state).unwrap();
        assert_eq!(state.outputs[&1].mode_size, Some((1366, 768)));
        assert!(state.topology_dirty);

        state.topology_dirty = false;
        send_mode(&mut server, 0, 800, 600);
        queue.blocking_dispatch(&mut state).unwrap();
        assert_eq!(state.outputs[&1].mode_size, Some((1366, 768)));
        assert!(!state.topology_dirty);

        send_mode(&mut server, 0x1, 1280, 720);
        queue.blocking_dispatch(&mut state).unwrap();
        assert_eq!(state.outputs[&1].mode_size, Some((1280, 720)));
        assert!(state.topology_dirty);
    }
}

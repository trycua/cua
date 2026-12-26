// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One Wayland client connection: the registry state every wlroots operation
//! shares, bounded round trips, and the globals the health report probes.

use super::compositor::{owner, WaylandCompositor};
use super::geometry::logical_output_size;
use super::primary_seat;
use std::collections::HashMap;
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_callback::WlCallback;
use wayland_client::protocol::wl_output::WlOutput;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::protocol::wl_shm::WlShm;
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::{wl_output, wl_registry, wl_shm};
use wayland_client::{event_created_child, Connection, Dispatch, Proxy as _, QueueHandle, WEnum};
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_handle_v1::{
    self as ftl_handle, ZwlrForeignToplevelHandleV1,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_manager_v1::{
    self as ftl_manager, ZwlrForeignToplevelManagerV1, EVT_TOPLEVEL_OPCODE,
};
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_frame_v1::{
    self as scrcopy_frame, ZwlrScreencopyFrameV1,
};
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

#[derive(Default)]
pub(super) struct Toplevel {
    pub(super) title: String,
    pub(super) app_id: String,
    pub(super) closed: bool,
    pub(super) activated: bool,
}

/// Per-capture in-flight state populated by the screencopy frame Dispatch.
#[derive(Default)]
pub(super) struct CaptureState {
    pub(super) buffer: Option<(wl_shm::Format, u32, u32, u32)>,
    pub(super) y_invert: bool,
    pub(super) ready: bool,
    pub(super) failed: bool,
}

#[derive(Default)]
pub(super) struct State {
    pub(super) manager: Option<ZwlrForeignToplevelManagerV1>,
    pub(super) toplevels: HashMap<u32, Toplevel>,
    // Live handles + a seat, kept so `click` can `activate` a target toplevel by
    // its window_id (foreign-toplevel protocol id) — the focus-based input model.
    pub(super) handles: HashMap<u32, ZwlrForeignToplevelHandleV1>,
    pub(super) seats: primary_seat::Seats<WlSeat>,
    // Virtual-pointer manager + output dimensions, so `click` can land a real
    // button press at the output centre (over the just-activated window).
    pub(super) vptr_manager: Option<ZwlrVirtualPointerManagerV1>,
    pub(super) output: Option<WlOutput>,
    /// Every advertised output and its wl_output v4 name, so a niri window
    /// capture can copy the output the window is on instead of only the first.
    pub(super) outputs: Vec<(WlOutput, Option<String>)>,
    /// wl_output v4 name of `output`, the output screencopy copies.
    pub(super) output_name: Option<String>,
    // Logical (post-transform) output size: virtual-pointer absolute motion
    // maps onto the output's logical box, so rotated outputs swap axes.
    pub(super) output_w: u32,
    pub(super) output_h: u32,
    pub(super) output_mode: (u32, u32),
    pub(super) output_transform: u32,
    // Native screencopy capture state.
    pub(super) scrcopy_manager: Option<ZwlrScreencopyManagerV1>,
    pub(super) shm: Option<WlShm>,
    pub(super) capture: CaptureState,
}

wayland_client::delegate_dispatch!(State: [WlCallback: Answered] => Answered);

// ── Bounded waits on an attested connection ──────────────────────────────────

/// How long one round trip with an attested compositor may take.
const ATTESTED_ROUNDTRIP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// An attested pointer action's deadline when its worker serves no tool call
/// with one (see [`crate::input::action`]).
pub(super) const ATTESTED_POINTER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);

/// The connection may still be usable after a timeout.
#[derive(Debug)]
pub(super) struct RoundTripTimedOut(&'static str);

impl std::fmt::Display for RoundTripTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} did not answer a Wayland round trip in time", self.0)
    }
}

impl std::error::Error for RoundTripTimedOut {}

/// Set when the `wl_display.sync` of a [`bounded_roundtrip`] is answered.
#[derive(Clone, Default)]
pub(super) struct Answered(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl<D: Dispatch<WlCallback, Answered>> Dispatch<WlCallback, Answered, D> for Answered {
    fn event(
        _: &mut D,
        _: &WlCallback,
        _: wayland_client::protocol::wl_callback::Event,
        answered: &Answered,
        _: &Connection,
        _: &QueueHandle<D>,
    ) {
        answered.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Dispatch events until `done(state)` or the deadline expires. Equivalent to
/// `blocking_dispatch` but with a hard timeout, so a compositor that never
/// answers (or a damage-gated copy) cannot wedge the recording hook path.
pub(super) fn dispatch_until<S: 'static>(
    queue: &mut wayland_client::EventQueue<S>,
    state: &mut S,
    deadline: std::time::Instant,
    what: &str,
    done: impl Fn(&S) -> bool,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        poll_until(queue, state, deadline, done)?,
        "wayland capture timed out waiting for {what}"
    );
    Ok(())
}

pub(super) fn poll_until<S: 'static>(
    queue: &mut wayland_client::EventQueue<S>,
    state: &mut S,
    deadline: std::time::Instant,
    done: impl Fn(&S) -> bool,
) -> anyhow::Result<bool> {
    use anyhow::Context as _;
    use std::os::fd::AsRawFd as _;
    loop {
        queue
            .dispatch_pending(state)
            .context("wayland dispatch failed")?;
        if done(state) {
            return Ok(true);
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        queue.flush().context("wayland flush failed")?;
        let Some(guard) = queue.prepare_read() else {
            continue; // events already queued — dispatch them
        };
        let fd = guard.connection_fd().as_raw_fd();
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        let n = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("poll on wayland fd failed");
        }
        if n == 0 {
            continue;
        }
        match guard.read() {
            Ok(_) => {}
            // Another reader (none in practice — one connection per capture)
            // or a spurious wakeup; loop and retry.
            Err(wayland_client::backend::WaylandError::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e).context("wayland read failed"),
        }
    }
}

/// Send `wl_display.sync` and dispatch until it is answered or `deadline`
/// (at most [`ATTESTED_ROUNDTRIP_TIMEOUT`] away) passes. `EventQueue::roundtrip`
/// blocks until the compositor answers, so a stalled one would hang the
/// call and leave a pressed button held.
pub(super) fn bounded_roundtrip<D>(
    connection: &Connection,
    queue: &mut wayland_client::EventQueue<D>,
    state: &mut D,
    deadline: std::time::Instant,
) -> anyhow::Result<()>
where
    D: Dispatch<WlCallback, Answered> + 'static,
{
    bounded_roundtrip_named(connection, queue, state, deadline, "niri")
}

pub(super) fn bounded_roundtrip_named<D>(
    connection: &Connection,
    queue: &mut wayland_client::EventQueue<D>,
    state: &mut D,
    deadline: std::time::Instant,
    who: &'static str,
) -> anyhow::Result<()>
where
    D: Dispatch<WlCallback, Answered> + 'static,
{
    let deadline = deadline.min(std::time::Instant::now() + ATTESTED_ROUNDTRIP_TIMEOUT);
    let answered = Answered::default();
    connection.display().sync(&queue.handle(), answered.clone());
    if !poll_until(queue, state, deadline, |_| {
        answered.0.load(std::sync::atomic::Ordering::Acquire)
    })? {
        return Err(RoundTripTimedOut(who).into());
    }
    Ok(())
}

/// A round trip bounded by `deadline` on an attested connection; elsewhere
/// the blocking one.
pub(super) fn sync_by<S: Dispatch<WlCallback, Answered> + 'static>(
    connection: &Connection,
    queue: &mut wayland_client::EventQueue<S>,
    state: &mut S,
    deadline: Option<std::time::Instant>,
) -> anyhow::Result<()> {
    match deadline {
        Some(deadline) => bounded_roundtrip(connection, queue, state, deadline),
        None => queue.roundtrip(state).map(drop).map_err(Into::into),
    }
}

/// The session's compositor when it attests its connections.
pub(super) fn attested() -> Option<&'static dyn WaylandCompositor> {
    owner().filter(|owner| owner.attests_connections().is_some())
}

/// The Wayland connection for capture or pointer input: a socket connected
/// within a deadline and proven to reach the recognised compositor when it is
/// `attested`.
pub(super) fn wayland_connection(
    attested: Option<&'static dyn WaylandCompositor>,
) -> anyhow::Result<Connection> {
    match attested {
        Some(compositor) => compositor.connect(),
        None => Ok(Connection::connect_to_env()?),
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            if interface == ZwlrForeignToplevelManagerV1::interface().name {
                let v = version.min(3);
                state.manager =
                    Some(registry.bind::<ZwlrForeignToplevelManagerV1, _, _>(name, v, qh, ()));
            } else if interface == WlSeat::interface().name {
                let v = version.min(7);
                state
                    .seats
                    .add(registry.bind::<WlSeat, _, _>(name, v, qh, ()));
            } else if interface == ZwlrVirtualPointerManagerV1::interface().name {
                state.vptr_manager = Some(registry.bind::<ZwlrVirtualPointerManagerV1, _, _>(
                    name,
                    version.min(2),
                    qh,
                    (),
                ));
            } else if interface == WlOutput::interface().name {
                let out = registry.bind::<WlOutput, _, _>(name, version.min(4), qh, ());
                state.outputs.push((out.clone(), None));
                if state.output.is_none() {
                    state.output = Some(out);
                }
            } else if interface == ZwlrScreencopyManagerV1::interface().name {
                state.scrcopy_manager = Some(registry.bind::<ZwlrScreencopyManagerV1, _, _>(
                    name,
                    version.min(3),
                    qh,
                    (),
                ));
            } else if interface == WlShm::interface().name {
                state.shm = Some(registry.bind::<WlShm, _, _>(name, version.min(1), qh, ()));
            }
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wayland_client::protocol::wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wayland_client::protocol::wl_seat::Event::Name { name } = event {
            state.seats.name(seat, name);
        }
    }
}

/// Whether a `wl_output.mode` event carries the protocol's `current` flag.
/// Compositors such as Mir emit every connector mode in order with only the
/// active mode flagged `current`, so accepting unflagged trailing modes would
/// overwrite the active output dimensions with a smaller resolution.
pub(super) fn is_current_output_mode(flags: WEnum<wl_output::Mode>) -> bool {
    match flags {
        WEnum::Value(mode) => mode.contains(wl_output::Mode::Current),
        WEnum::Unknown(bits) => bits & wl_output::Mode::Current.bits() != 0,
    }
}

impl Dispatch<WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        output: &WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = &event {
            if let Some(entry) = state
                .outputs
                .iter_mut()
                .find(|(handle, _)| handle == output)
            {
                entry.1 = Some(name.clone());
            }
            if state.output.as_ref() == Some(output) {
                state.output_name = Some(name.clone());
            }
            return;
        }
        if state.output.as_ref() != Some(output) {
            return;
        }
        // Track only the primary output's current mode so virtual-pointer
        // extents and the origin-centre default match the active resolution
        // rather than trailing non-current modes or secondary outputs. Modes
        // are reported in the panel's native orientation; the geometry
        // transform turns them into the logical frame input coordinates use.
        match event {
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } if is_current_output_mode(flags) && width > 0 && height > 0 => {
                state.output_mode = (width as u32, height as u32);
            }
            wl_output::Event::Geometry {
                transform: WEnum::Value(transform),
                ..
            } => {
                state.output_transform = transform as u32;
            }
            _ => return,
        }
        (state.output_w, state.output_h) =
            logical_output_size(state.output_mode, state.output_transform);
    }
}

wayland_client::delegate_noop!(State: ignore ZwlrVirtualPointerManagerV1);

wayland_client::delegate_noop!(State: ignore ZwlrVirtualPointerV1);

wayland_client::delegate_noop!(State: ignore WlShm);

wayland_client::delegate_noop!(State: ignore WlShmPool);

wayland_client::delegate_noop!(State: ignore WlBuffer);

wayland_client::delegate_noop!(State: ignore ZwlrScreencopyManagerV1);

impl Dispatch<ZwlrScreencopyFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrScreencopyFrameV1,
        event: scrcopy_frame::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            scrcopy_frame::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                if let WEnum::Value(format) = format {
                    state.capture.buffer = Some((format, width, height, stride));
                } else {
                    state.capture.failed = true;
                }
            }
            scrcopy_frame::Event::Flags {
                flags: WEnum::Value(f),
            } => {
                state.capture.y_invert = f.contains(scrcopy_frame::Flags::YInvert);
            }
            scrcopy_frame::Event::Ready { .. } => {
                state.capture.ready = true;
            }
            scrcopy_frame::Event::Failed => {
                state.capture.failed = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for State {
    fn event(
        _state: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        _event: ftl_manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // The `toplevel` event creates a handle object (see event_created_child!);
        // the handle's own events carry the title/app_id we collect below.
    }

    event_created_child!(State, ZwlrForeignToplevelManagerV1, [
        EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        handle: &ZwlrForeignToplevelHandleV1,
        event: ftl_handle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let id = handle.id().protocol_id();
        state.handles.entry(id).or_insert_with(|| handle.clone());
        let tl = state.toplevels.entry(id).or_default();
        match event {
            ftl_handle::Event::Title { title } => tl.title = title,
            ftl_handle::Event::AppId { app_id } => tl.app_id = app_id,
            ftl_handle::Event::State { state } => {
                tl.activated = foreign_toplevel_state_is_activated(&state)
            }
            ftl_handle::Event::Closed => tl.closed = true,
            _ => {}
        }
    }
}

fn foreign_toplevel_state_is_activated(state: &[u8]) -> bool {
    state
        .chunks_exact(std::mem::size_of::<u32>())
        .any(|bytes| u32::from_ne_bytes(bytes.try_into().expect("four-byte state")) == 2)
}

#[derive(Debug, thiserror::Error)]
#[error("compositor does not expose {0}")]
pub(super) struct ProtocolUnsupported(pub(super) &'static str);

/// Snapshot of which wlroots manager globals the running compositor advertises.
/// Used by the `health_report` Wayland backend probe to distinguish a working
/// session from one missing screencopy or virtual-pointer support.
#[derive(Default, Clone, Debug)]
pub struct WaylandManagers {
    pub foreign_toplevel: bool,
    pub screencopy: bool,
    pub virtual_pointer: bool,
    pub wl_shm: bool,
    /// Staging `ext-image-copy-capture-v1` manager — sway 1.10+, labwc
    /// 0.8+, KDE 6.2+, GNOME mutter 47+.
    pub ext_image_copy_capture: bool,
    /// Companion `ext-output-image-capture-source-v1` source manager —
    /// required to capture a `wl_output` via the staging protocol.
    pub ext_output_image_capture_source: bool,
}

/// Perform a single registry roundtrip and report which of the manager
/// interfaces the doctor cares about advertise themselves. Returns `Err` only
/// when we can't even open a Wayland connection — a successful connect with
/// no managers still resolves to an all-false snapshot.
pub fn probe_managers() -> anyhow::Result<WaylandManagers> {
    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut state = State::default();
    queue.roundtrip(&mut state)?;
    // Reuse the existing State for wlroots managers, then do a parallel
    // probe for staging ext-image-copy-capture interfaces by walking the
    // raw registry events (no binding required — we only need presence).
    let ext_probe = probe_ext_interfaces().unwrap_or_default();
    Ok(WaylandManagers {
        foreign_toplevel: state.manager.is_some(),
        screencopy: state.scrcopy_manager.is_some(),
        virtual_pointer: state.vptr_manager.is_some(),
        wl_shm: state.shm.is_some(),
        ext_image_copy_capture: ext_probe.image_copy_capture,
        ext_output_image_capture_source: ext_probe.output_image_capture_source,
    })
}

#[derive(Default, Clone, Copy, Debug)]
struct ExtInterfaceProbe {
    image_copy_capture: bool,
    output_image_capture_source: bool,
}

/// Probe registry for `ext-image-copy-capture-v1` + companion source manager
/// presence without binding them. Cheap (one roundtrip) and side-effect
/// free.
fn probe_ext_interfaces() -> anyhow::Result<ExtInterfaceProbe> {
    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue::<ExtProbeState>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut state = ExtProbeState::default();
    queue.roundtrip(&mut state)?;
    Ok(state.probe)
}

#[derive(Default)]
struct ExtProbeState {
    probe: ExtInterfaceProbe,
}

impl Dispatch<wl_registry::WlRegistry, ()> for ExtProbeState {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { interface, .. } = event {
            match interface.as_str() {
                "ext_image_copy_capture_manager_v1" => {
                    state.probe.image_copy_capture = true;
                }
                "ext_output_image_capture_source_manager_v1" => {
                    state.probe.output_image_capture_source = true;
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_niri_that_stops_answering_ends_the_round_trip_at_its_deadline() {
        // A compositor end that reads nothing and answers nothing.
        let (client, _server) = std::os::unix::net::UnixStream::pair().unwrap();
        let connection = wayland_client::Connection::from_socket(client).unwrap();
        let mut queue = connection.new_event_queue::<super::State>();
        let mut state = super::State::default();
        let started = std::time::Instant::now();
        let stalled = super::bounded_roundtrip(
            &connection,
            &mut queue,
            &mut state,
            started + std::time::Duration::from_millis(200),
        )
        .unwrap_err();
        assert_eq!(
            stalled.to_string(),
            "niri did not answer a Wayland round trip in time"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn foreign_toplevel_state_requires_activated_value() {
        let states = [0_u32, 2_u32, 3_u32]
            .into_iter()
            .flat_map(u32::to_ne_bytes)
            .collect::<Vec<_>>();
        assert!(foreign_toplevel_state_is_activated(&states));

        let inactive = [0_u32, 1_u32, 3_u32]
            .into_iter()
            .flat_map(u32::to_ne_bytes)
            .collect::<Vec<_>>();
        assert!(!foreign_toplevel_state_is_activated(&inactive));
    }

    #[test]
    fn foreign_toplevel_state_ignores_incomplete_wire_values() {
        assert!(!foreign_toplevel_state_is_activated(&[2, 0, 0]));
    }
}
